//! Which kernel routes a writer may touch: only the ones it added.
//!
//! RFC 4271 §3.2 leaves it to local policy "whether a BGP route should override
//! a route to the same destination installed by another source". The policy
//! here is that it never does. A static, IGP or connected route, or another BGP
//! speaker's, is neither replaced nor deleted, even with the writer's own
//! prefix, table and metric.
//!
//! # How a route is known to be the writer's
//!
//! Not by `RTPROT_BGP`, which every BGP speaker uses. The writer remembers
//! exactly what it added — prefix, table, metric, type, gateway and interface —
//! and removes only a route that matches all of it and carries `RTPROT_BGP`. A
//! [`RouteLedger`] lets a caller keep that record beyond the process.
//!
//! # Operations used
//!
//! `NLM_F_REPLACE` is never used: it replaces whichever route is first for the
//! prefix, table and metric, whoever added it.
//!
//! - A route is added with `NLM_F_EXCL`, which fails if anything holds the
//!   prefix at that metric. The check and the write are one kernel operation.
//! - A route of the writer's is changed by appending the new one beside it and
//!   then deleting the old one by all its attributes. The prefix is never
//!   without a route. For IPv6 the two are briefly an ECMP set.
//! - A delete names every attribute, so it matches no other source's route.
//!
//! # A removal that fails
//!
//! A route the writer could not delete is still its own: it stays on record,
//! is deleted before anything else is written for its destination, and is tried
//! again by [`FibWrite::cleanup`](super::FibWrite::cleanup). That includes a
//! replacement whose old route could not be deleted: both routes are then
//! removed.
//!
//! # Limits
//!
//! Netlink has no compare-and-swap, so against another writer acting at the
//! same time:
//!
//! - If another writer replaced one of this writer's routes, the next change
//!   appends beside the newcomer before the missing old route is noticed. For
//!   IPv6 the two share the traffic until the appended route is removed again.
//! - A route another writer appends or prepends beside one of this writer's is
//!   left alone, and may be the one the kernel prefers.
//! - A route another speaker adds that is identical in every attribute listed
//!   above, in place of one of this writer's, cannot be told apart from it.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::IpAddr,
    sync::{Arc, Mutex, PoisonError},
};

use super::ImmediateNextHop;

/// What a route of the writer's does with traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Forwarding {
    /// Forward to this immediate next hop.
    Via(ImmediateNextHop),
    /// Discard (`RTN_BLACKHOLE`).
    Blackhole,
}

impl Forwarding {
    /// Whether the kernel would treat the two as one route for one prefix:
    /// flags such as `onlink` do not tell IPv6 routes apart, and a route added
    /// without naming an interface is given one.
    fn same_hop(self, other: Self) -> bool {
        match (self, other) {
            (Self::Blackhole, Self::Blackhole) => true,
            (Self::Via(a), Self::Via(b)) => {
                a.gateway == b.gateway
                    && (a.interface == b.interface
                        || a.interface.is_none()
                        || b.interface.is_none())
            }
            _ => false,
        }
    }
}

/// A route the writer added, with everything needed to remove exactly it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OwnedRoute {
    /// Destination network.
    pub destination: IpAddr,
    /// Destination prefix length.
    pub prefix_len: u8,
    /// Routing table.
    pub table: u32,
    /// `RTA_PRIORITY`.
    pub metric: u32,
    /// Type and next hop.
    pub forwarding: Forwarding,
}

/// The durable record of which routes are the writer's own.
///
/// The writer changes the kernel only once the change of ownership it makes is
/// recorded: if [`record`](Self::record) fails, nothing is written. So a record
/// may name a route the kernel does not hold, but never misses one it does,
/// wherever the process stops.
pub trait RouteLedger: Send + Sync + 'static {
    /// Records durably that the writer is about to hold each of `adding` and
    /// to remove each of `removing`.
    ///
    /// # Errors
    ///
    /// If that cannot be made durable. The ledger then
    /// [fails](Self::failure) every call until [`recover`](Self::recover).
    fn record(&self, adding: &[OwnedRoute], removing: &[OwnedRoute]) -> io::Result<()>;

    /// [`record`](Self::record) for a batch of writes about to be made, so that
    /// one sync covers them all and the call each write then makes costs none.
    ///
    /// # Errors
    ///
    /// As [`record`](Self::record).
    fn prepare(&self, adding: &[OwnedRoute], removing: &[OwnedRoute]) -> io::Result<()> {
        self.record(adding, removing)
    }

    /// The writer no longer holds `route`: removed, gone, or never added. A
    /// failure to note it is the ledger's to remember and
    /// [report](Self::failure).
    fn removed(&self, route: &OwnedRoute);

    /// Why nothing can be recorded, if nothing can.
    fn failure(&self) -> Option<String>;

    /// Makes the ledger usable again, given every route the writer holds.
    ///
    /// # Errors
    ///
    /// If it still cannot be written.
    fn recover(&self, held: &[OwnedRoute]) -> io::Result<()>;
}

/// A change a writer is about to make to its route for one prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    /// Destination network.
    pub destination: IpAddr,
    /// Destination prefix length.
    pub prefix_len: u8,
    /// What the route will do; `None` removes it.
    pub to: Option<Forwarding>,
}

/// Why a write was not made: the change could not be recorded.
#[derive(Debug)]
pub struct Unrecorded(String);

impl std::fmt::Display for Unrecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "not written, because it could not be recorded: {}",
            self.0
        )
    }
}

impl std::error::Error for Unrecorded {}

/// Whether a write failed because it could not be recorded, so that the kernel
/// was left as it was.
#[must_use]
// The method path clippy prefers is unreadable for a trait object.
#[allow(clippy::redundant_closure_for_method_calls)]
pub fn is_unrecorded(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<Unrecorded>())
}

/// The error for a change that could not be recorded.
#[must_use]
pub fn unrecorded(reason: &io::Error) -> io::Error {
    io::Error::other(Unrecorded(reason.to_string()))
}

/// How many routes a writer holds, by family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RouteCount {
    /// IPv4 routes.
    pub v4: usize,
    /// IPv6 routes.
    pub v6: usize,
}

impl RouteCount {
    fn of(&mut self, destination: IpAddr) -> &mut usize {
        match destination {
            IpAddr::V4(_) => &mut self.v4,
            IpAddr::V6(_) => &mut self.v6,
        }
    }
}

/// The route in force for each destination, counted as they change.
#[derive(Default)]
struct Held {
    routes: HashMap<(IpAddr, u8), Forwarding>,
    count: RouteCount,
}

impl Held {
    fn insert(&mut self, key: (IpAddr, u8), forwarding: Forwarding) {
        if self.routes.insert(key, forwarding).is_none() {
            *self.count.of(key.0) += 1;
        }
    }

    fn remove(&mut self, key: &(IpAddr, u8)) {
        if self.routes.remove(key).is_some() {
            *self.count.of(key.0) -= 1;
        }
    }
}

/// The routes that have to go, by destination, counted as they change.
#[derive(Default)]
struct Owed {
    routes: HashMap<(IpAddr, u8), Vec<OwnedRoute>>,
    count: RouteCount,
}

impl Owed {
    fn insert(&mut self, route: OwnedRoute) {
        let key = (route.destination, route.prefix_len);
        let routes = self.routes.entry(key).or_default();
        if !routes.contains(&route) {
            routes.push(route);
            *self.count.of(route.destination) += 1;
        }
    }

    fn remove(&mut self, route: &OwnedRoute) {
        let key = (route.destination, route.prefix_len);
        if let Some(routes) = self.routes.get_mut(&key)
            && let Some(at) = routes.iter().position(|r| r == route)
        {
            routes.remove(at);
            *self.count.of(route.destination) -= 1;
            if routes.is_empty() {
                self.routes.remove(&key);
            }
        }
    }
}

/// The three kernel operations ownership is built from.
pub(crate) trait RouteOps {
    /// `NLM_F_CREATE | NLM_F_EXCL`. Fails with
    /// [`io::ErrorKind::AlreadyExists`] if any route holds the destination at
    /// this metric in this table.
    fn add(&self, route: &OwnedRoute) -> impl Future<Output = io::Result<()>> + Send;

    /// `NLM_F_CREATE | NLM_F_APPEND`: beside whatever is there. Fails with
    /// [`io::ErrorKind::AlreadyExists`] if an identical route is there.
    fn append(&self, route: &OwnedRoute) -> impl Future<Output = io::Result<()>> + Send;

    /// `RTM_DELROUTE` naming every attribute. `false` if no route matched.
    fn delete(&self, route: &OwnedRoute) -> impl Future<Output = io::Result<bool>> + Send;
}

/// The error for a prefix another route holds at the writer's metric.
fn occupied() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "another route holds this prefix at this metric; it is left alone",
    )
}

/// The routes one writer holds, and the only ways it changes them.
///
/// Calls for one destination must not overlap.
pub(crate) struct Ownership {
    table: u32,
    metric: u32,
    /// The route in force for each destination.
    held: Mutex<Held>,
    /// Routes of the writer's that may be in the kernel and have to go. With
    /// `held`, this names every route of the writer's that is there.
    owed: Mutex<Owed>,
    ledger: Option<Arc<dyn RouteLedger>>,
}

impl Ownership {
    pub(crate) fn new(table: u32, metric: u32) -> Self {
        Self {
            table,
            metric,
            held: Mutex::default(),
            owed: Mutex::default(),
            ledger: None,
        }
    }

    pub(crate) fn set_ledger(&mut self, ledger: Arc<dyn RouteLedger>) {
        self.ledger = Some(ledger);
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        // The map is only read or written whole entries at a time.
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owed(&self) -> std::sync::MutexGuard<'_, Owed> {
        self.owed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that `route` may be in the kernel and has to go.
    fn owe(&self, route: OwnedRoute) {
        self.owed().insert(route);
    }

    /// `route` is no longer owed.
    fn settle(&self, route: &OwnedRoute) {
        self.owed().remove(route);
    }

    /// Removes every route owed for one destination. Each is tried; the first
    /// error is returned, and what failed stays owed.
    async fn sweep<K: RouteOps>(&self, kernel: &K, key: (IpAddr, u8)) -> io::Result<()> {
        let routes = self.owed().routes.get(&key).cloned().unwrap_or_default();
        let mut failed = None;
        for route in routes {
            let result = match self.record(&[], &[route]) {
                // `false` is success too: it is not there to remove.
                Ok(()) => kernel.delete(&route).await.map(drop),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => {
                    self.settle(&route);
                    self.removed(&route);
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Whether some route could not be removed and waits for
    /// [`cleanup`](Self::cleanup).
    pub(crate) fn unfinished(&self) -> bool {
        !self.owed().routes.is_empty()
    }

    /// Tries again to remove every owed route, and returns the destinations
    /// that now owe none. Fails only if a removal [cannot be
    /// recorded](is_unrecorded) before any destination was cleared; otherwise
    /// the cleared ones are returned and the next call reports it.
    pub(crate) async fn cleanup<K: RouteOps>(&self, kernel: &K) -> io::Result<Vec<(IpAddr, u8)>> {
        let keys: Vec<(IpAddr, u8)> = self.owed().routes.keys().copied().collect();
        let mut cleared = Vec::new();
        for key in keys {
            match self.sweep(kernel, key).await {
                Ok(()) => cleared.push(key),
                Err(e) if is_unrecorded(&e) && cleared.is_empty() => return Err(e),
                Err(e) if is_unrecorded(&e) => break,
                Err(_) => {}
            }
        }
        Ok(cleared)
    }

    /// Records a change before it is made. Without a ledger there is nothing
    /// to lose.
    fn record(&self, adding: &[OwnedRoute], removing: &[OwnedRoute]) -> io::Result<()> {
        match &self.ledger {
            Some(ledger) => ledger.record(adding, removing).map_err(|e| unrecorded(&e)),
            None => Ok(()),
        }
    }

    fn removed(&self, route: &OwnedRoute) {
        if let Some(ledger) = &self.ledger {
            ledger.removed(route);
        }
    }

    fn route(&self, (destination, prefix_len): (IpAddr, u8), forwarding: Forwarding) -> OwnedRoute {
        OwnedRoute {
            destination,
            prefix_len,
            table: self.table,
            metric: self.metric,
            forwarding,
        }
    }

    /// Every route of the writer's that may be in the kernel.
    pub(crate) fn held_routes(&self) -> Vec<OwnedRoute> {
        let mut routes: Vec<OwnedRoute> = self
            .held()
            .routes
            .iter()
            .map(|(key, forwarding)| self.route(*key, *forwarding))
            .collect();
        routes.extend(self.owed().routes.values().flatten());
        routes
    }

    /// How many routes [`held_routes`](Self::held_routes) would return.
    pub(crate) fn held_count(&self) -> RouteCount {
        let held = self.held().count;
        let owed = self.owed().count;
        RouteCount {
            v4: held.v4 + owed.v4,
            v6: held.v6 + owed.v6,
        }
    }

    /// Records what `changes` are about to do, in one step.
    pub(crate) fn prepare(&self, changes: &[Change]) -> io::Result<()> {
        let Some(ledger) = &self.ledger else {
            return Ok(());
        };
        let (mut adding, mut removing) = (Vec::new(), Vec::new());
        {
            let held = self.held();
            let owed = self.owed();
            for change in changes {
                let key = (change.destination, change.prefix_len);
                let old = held.routes.get(&key).copied();
                if let Some(to) = change.to {
                    adding.push(self.route(key, to));
                }
                if let Some(old) = old.filter(|old| Some(*old) != change.to) {
                    removing.push(self.route(key, old));
                }
                removing.extend(owed.routes.get(&key).into_iter().flatten());
            }
        }
        ledger
            .prepare(&adding, &removing)
            .map_err(|e| unrecorded(&e))
    }

    /// Tries to make the ledger usable again.
    pub(crate) fn recover(&self) -> io::Result<()> {
        match &self.ledger {
            Some(ledger) => ledger.recover(&self.held_routes()),
            None => Ok(()),
        }
    }

    /// Removes a route an earlier writer recorded, if exactly it is there.
    pub(crate) async fn remove_left_behind<K: RouteOps>(
        &self,
        kernel: &K,
        route: &OwnedRoute,
    ) -> io::Result<bool> {
        self.record(&[], std::slice::from_ref(route))?;
        match kernel.delete(route).await {
            Ok(there) => {
                self.removed(route);
                Ok(there)
            }
            Err(e) => {
                self.owe(*route);
                Err(e)
            }
        }
    }

    /// Makes the writer's route for the destination `forwarding`.
    ///
    /// If the change [cannot be recorded](is_unrecorded) nothing is written,
    /// and what the writer held it still holds. On any other error no route
    /// of the writer's is in force for the destination: the one it held before
    /// is removed, since what it stood for has been superseded, and one that
    /// cannot be removed now is [owed](Self::cleanup).
    /// [`io::ErrorKind::AlreadyExists`] means another route holds the
    /// destination.
    pub(crate) async fn set<K: RouteOps>(
        &self,
        kernel: &K,
        destination: IpAddr,
        prefix_len: u8,
        forwarding: Forwarding,
    ) -> io::Result<()> {
        let key = (destination, prefix_len);
        let new = OwnedRoute {
            destination,
            prefix_len,
            table: self.table,
            metric: self.metric,
            forwarding,
        };
        let result = self.replace(kernel, key, new).await;
        if result.as_ref().is_err_and(|e| !is_unrecorded(e)) {
            // What this cannot remove stays owed.
            let _ = self.remove(kernel, destination, prefix_len).await;
        }
        result
    }

    /// Puts `new` in place of whatever the writer has for the destination.
    async fn replace<K: RouteOps>(
        &self,
        kernel: &K,
        key: (IpAddr, u8),
        new: OwnedRoute,
    ) -> io::Result<()> {
        // Nothing is written beside a route that has still to go.
        self.sweep(kernel, key).await?;
        let old = self.held().routes.get(&key).map(|forwarding| OwnedRoute {
            forwarding: *forwarding,
            ..new
        });
        match old {
            None => self.add_alone(kernel, key, new).await,
            Some(old) if old == new => self.keep(kernel, key, new).await,
            Some(old) => self.change(kernel, key, old, new).await,
        }
    }

    /// Adds `new` where the writer holds nothing.
    async fn add_alone<K: RouteOps>(
        &self,
        kernel: &K,
        key: (IpAddr, u8),
        new: OwnedRoute,
    ) -> io::Result<()> {
        self.record(&[new], &[])?;
        match kernel.add(&new).await {
            Ok(()) => {
                self.held().insert(key, new.forwarding);
                Ok(())
            }
            Err(e) => {
                self.removed(&new);
                self.held().remove(&key);
                Err(if e.kind() == io::ErrorKind::AlreadyExists {
                    occupied()
                } else {
                    e
                })
            }
        }
    }

    /// Makes sure a route already held is still there, restoring it if the
    /// kernel dropped it (a link going down does that silently).
    async fn keep<K: RouteOps>(
        &self,
        kernel: &K,
        key: (IpAddr, u8),
        route: OwnedRoute,
    ) -> io::Result<()> {
        // Adding it again is a write like any other.
        self.record(&[route], &[])?;
        match kernel.add(&route).await {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            Err(_) => {}
        }
        // Something is there. Ours if appending it again is a duplicate.
        match kernel.append(&route).await {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
            Ok(()) => self.give_way(kernel, key, route).await,
        }
    }

    /// Gives up `route`, the writer's, which another route stands beside or in
    /// the way of. The destination is blocked whether or not `route` can be
    /// removed now.
    async fn give_way<K: RouteOps>(
        &self,
        kernel: &K,
        key: (IpAddr, u8),
        route: OwnedRoute,
    ) -> io::Result<()> {
        self.owe(route);
        self.held().remove(&key);
        match self.sweep(kernel, key).await {
            Err(e) if is_unrecorded(&e) => Err(e),
            _ => Err(occupied()),
        }
    }

    /// Replaces `old`, the writer's, with `new` without a gap.
    async fn change<K: RouteOps>(
        &self,
        kernel: &K,
        key: (IpAddr, u8),
        old: OwnedRoute,
        new: OwnedRoute,
    ) -> io::Result<()> {
        // Both halves before either: a crash between the two kernel writes
        // leaves both routes, and both are on record.
        self.record(&[new], &[old])?;
        match kernel.append(&new).await {
            Ok(()) => match kernel.delete(&old).await {
                Ok(true) => {
                    self.held().insert(key, new.forwarding);
                    self.removed(&old);
                    Ok(())
                }
                // The old route had gone, so `new` may sit beside a stranger.
                Ok(false) => {
                    self.owe(new);
                    self.held().remove(&key);
                    self.removed(&old);
                    self.sweep(kernel, key).await?;
                    self.add_alone(kernel, key, new).await
                }
                // Both are there. The old one is still held, and the caller
                // removes it along with this one.
                Err(e) => {
                    self.owe(new);
                    Err(e)
                }
            },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                self.removed(&new);
                if old.forwarding.same_hop(new.forwarding) {
                    // The kernel counts them as one route, and has it.
                    return Ok(());
                }
                // An identical route that is not ours is there.
                self.give_way(kernel, key, old).await
            }
            Err(e) => {
                self.removed(&new);
                Err(e)
            }
        }
    }

    /// Removes the writer's routes for the destination, if it has any.
    pub(crate) async fn remove<K: RouteOps>(
        &self,
        kernel: &K,
        destination: IpAddr,
        prefix_len: u8,
    ) -> io::Result<()> {
        let key = (destination, prefix_len);
        let held = self.held().routes.get(&key).copied();
        if let Some(forwarding) = held {
            let route = self.route(key, forwarding);
            // Unrecorded, it stays held.
            self.record(&[], &[route])?;
            self.owe(route);
            self.held().remove(&key);
        }
        self.sweep(kernel, key).await
    }
}

#[cfg(test)]
mod tests;
