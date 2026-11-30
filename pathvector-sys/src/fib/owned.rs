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

/// Hears of every route the writer adds and stops holding, so that the record
/// of what is its own can outlive the process.
///
/// A record is kept before the kernel is asked, so it can name a route the
/// kernel never got, but never misses one it did.
pub trait RouteLedger: Send + Sync + 'static {
    /// The writer is about to ask the kernel for `route`.
    fn adding(&self, route: &OwnedRoute);
    /// The writer does not hold `route`: removed, gone, or never added.
    fn removed(&self, route: &OwnedRoute);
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
    held: Mutex<HashMap<(IpAddr, u8), Forwarding>>,
    ledger: Option<Arc<dyn RouteLedger>>,
}

impl Ownership {
    pub(crate) fn new(table: u32, metric: u32) -> Self {
        Self {
            table,
            metric,
            held: Mutex::new(HashMap::new()),
            ledger: None,
        }
    }

    pub(crate) fn set_ledger(&mut self, ledger: Arc<dyn RouteLedger>) {
        self.ledger = Some(ledger);
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<(IpAddr, u8), Forwarding>> {
        // The map is only read or written whole entries at a time.
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn adding(&self, route: &OwnedRoute) {
        if let Some(ledger) = &self.ledger {
            ledger.adding(route);
        }
    }

    fn removed(&self, route: &OwnedRoute) {
        if let Some(ledger) = &self.ledger {
            ledger.removed(route);
        }
    }

    /// Makes the writer's route for the destination `forwarding`.
    ///
    /// On any error the writer holds no route for the destination: the one it
    /// held before is removed, since what it stood for has been superseded.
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
        let old = self
            .held()
            .get(&key)
            .copied()
            .map(|forwarding| OwnedRoute { forwarding, ..new });
        let result = match old {
            None => self.add_alone(kernel, key, new).await,
            Some(old) if old == new => self.keep(kernel, key, new).await,
            Some(old) => self.change(kernel, key, old, new).await,
        };
        if result.is_err() {
            // If this fails too, the route stays held and the next withdrawal
            // tries again.
            let _ = self.remove(kernel, destination, prefix_len).await;
        }
        result
    }

    /// Adds `new` where the writer holds nothing.
    async fn add_alone<K: RouteOps>(
        &self,
        kernel: &K,
        key: (IpAddr, u8),
        new: OwnedRoute,
    ) -> io::Result<()> {
        self.adding(&new);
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
        match kernel.add(&route).await {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            Err(_) => {}
        }
        // Something is there. Ours if appending it again is a duplicate.
        match kernel.append(&route).await {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
            Ok(()) => {
                kernel.delete(&route).await?;
                self.held().remove(&key);
                self.removed(&route);
                Err(occupied())
            }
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
        self.adding(&new);
        match kernel.append(&new).await {
            Ok(()) => {
                if kernel.delete(&old).await? {
                    self.held().insert(key, new.forwarding);
                    self.removed(&old);
                    return Ok(());
                }
                // The old route had gone, so `new` may sit beside a stranger.
                kernel.delete(&new).await?;
                self.removed(&old);
                self.held().remove(&key);
                self.add_alone(kernel, key, new).await
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                self.removed(&new);
                if old.forwarding.same_hop(new.forwarding) {
                    // The kernel counts them as one route, and has it.
                    return Ok(());
                }
                // An identical route that is not ours is there.
                kernel.delete(&old).await?;
                self.held().remove(&key);
                self.removed(&old);
                Err(occupied())
            }
            Err(e) => {
                self.removed(&new);
                Err(e)
            }
        }
    }

    /// Removes the writer's route for the destination, if it holds one.
    pub(crate) async fn remove<K: RouteOps>(
        &self,
        kernel: &K,
        destination: IpAddr,
        prefix_len: u8,
    ) -> io::Result<()> {
        let key = (destination, prefix_len);
        let Some(forwarding) = self.held().get(&key).copied() else {
            return Ok(());
        };
        let route = OwnedRoute {
            destination,
            prefix_len,
            table: self.table,
            metric: self.metric,
            forwarding,
        };
        // `false` is success too: it is not there to remove.
        kernel.delete(&route).await?;
        self.held().remove(&key);
        self.removed(&route);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
