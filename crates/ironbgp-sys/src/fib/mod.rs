//! Kernel FIB integration via Linux netlink (`RTM_NEWROUTE` / `RTM_DELROUTE`).
//!
//! # Design
//!
//! Three components cooperate to provide live next-hop reachability to the BGP
//! decision process:
//!
//! - [`FibSnapshot`] — an in-memory copy of the **IGP / kernel routing table**
//!   for one or both address families. Cheap to query under a shared `RwLock`.
//! - [`KernelFib`] — drives the snapshot: dumps the initial kernel FIB on
//!   startup and then applies `RTM_NEWROUTE` / `RTM_DELROUTE` netlink events as
//!   they arrive. Signals change via a `watch` channel so the daemon can
//!   re-evaluate best-paths whose next-hops were affected. It supervises its
//!   netlink connection: when notifications are lost (`ENOBUFS`), the
//!   connection ends, or a dump is incomplete or inconsistent, it marks the
//!   snapshot [`Degraded`](SnapshotHealth::Degraded) and dumps the table again
//!   (see [Recovery](#recovery)).
//! - [`KernelOracle`] — a thin wrapper that consumers can hold to query
//!   the snapshot and its [`SnapshotHealth`]; see `ironbgpd::fib` for the
//!   `NextHopOracle` impl.
//!
//! # BGP route exclusion
//!
//! Routes tagged `RTPROT_BGP` (protocol 186) are **excluded** from
//! [`FibSnapshot`].  This matches the approach used by BIRD (`krt.c`
//! protocol-tag filter) and FRR/Zebra (`rtm_protocol` skip in
//! `kernel_netlink.c`).  The reasons are:
//!
//! 1. **No feedback loop** — every route `FibWriter` installs generates a
//!    `RTM_NEWROUTE` multicast event.  Including it in the snapshot would fire
//!    `change_tx`, waking the event loop and triggering a full `recompute_all`
//!    scan over the Loc-RIB — for every single FIB install.
//!
//! 2. **Semantic correctness** — the oracle answers "is there an IGP/kernel
//!    path to this next-hop?"  BGP routes are *destinations* we compute from,
//!    not the IGP paths we use to *reach* BGP next-hops.  Recursive next-hop
//!    resolution (a BGP route whose next-hop is itself reachable only via
//!    another BGP route) is a distinct, explicitly opt-in feature not yet
//!    implemented here.
//!
//! Recursive next-hop resolution is explicitly not implemented (#249).
//!
//! # Routes the writer did not add
//!
//! [`FibWriter`] never replaces or deletes a route it did not add: a static,
//! IGP or connected route, or another BGP speaker's, survives even at the
//! writer's own prefix, table and metric. An install over one fails with
//! [`io::ErrorKind::AlreadyExists`]. `RTPROT_BGP` does not identify the
//! writer; its own record of what it added does, which a [`RouteLedger`] can
//! keep beyond the process. The rules and their limits are in the `owned`
//! module.
//!
//! # Platform behaviour
//!
//! On Linux the implementation uses one `rtnetlink` connection per
//! supervised session: a `NETLINK_ROUTE` socket subscribed to the IPv4 and
//! IPv6 route groups, which also carries the route dumps so that dump replies
//! and change events arrive in one ordered stream.
//!
//! On non-Linux platforms (macOS, used for development) the module compiles but
//! [`KernelFib::spawn`] is a no-op. The snapshot stays empty and the
//! daemon falls back to `AlwaysReachable`. `FibWriter::new` fails with
//! [`io::ErrorKind::Unsupported`], so no route is ever reported as installed.
//!
//! # Startup sequence
//!
//! To avoid a race between the initial dump and arriving change events:
//!
//! 1. Open the multicast socket and subscribe to route groups **first**.
//! 2. Dump the current kernel FIB into a fresh snapshot, over the same socket.
//! 3. Apply the events that arrived during or after the dump (idempotent).
//!
//! This guarantees the snapshot is always at least as fresh as the kernel
//! table at the time the dump completed.
//!
//! # Recovery
//!
//! netlink(7): "Netlink is not a reliable protocol", and when a listener's
//! receive buffer is full "the message will be dropped and the kernel and the
//! user-space process will no longer have the same view of kernel state. It
//! is up to the application to detect when this happens (via the `ENOBUFS`
//! error returned by recvmsg(2)) and resynchronize." Subscribing before the
//! first dump does not prevent later losses, so [`KernelFib::spawn`] runs a
//! supervisor that:
//!
//! - detects an overrun (`ENOBUFS`, which `netlink-proto` reports as an
//!   `NLMSG_OVERRUN` message), the end of the connection, a dump that stops
//!   without `NLMSG_DONE` or fails, and a dump that may have missed routes
//!   because the table changed while it ran (or the kernel set
//!   `NLM_F_DUMP_INTR`);
//! - reports each through [`FibStatus`] / [`SnapshotHealth`];
//! - waits with [`ResyncBackoff`] delays (applying the notifications it still
//!   receives), dumps both families again and swaps the result in with a
//!   single move under the write lock;
//! - reconnects with the same delays when the connection is gone;
//! - compares the snapshot with a dump every [`CheckInterval`] while nothing
//!   says it is stale, since a few divergences give no sign (ADR-114).
//!
//! While degraded, lookups answer from the last snapshot (stale but
//! flagged); see [`SnapshotHealth`] for why they are not refused. The
//! supervisor and the evidence for each detection rule are in the
//! `supervisor` module.

use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU32,
    sync::{Arc, RwLock},
};

use tokio::sync::watch;

mod health;
pub use health::{
    CheckInterval, DegradedCause, Divergence, DumpTimeout, FibStatus, IoFailure, ResyncBackoff,
    ResyncBackoffError, SnapshotChecks, SnapshotHealth,
};

// Generic over the kernel port; on other platforms only the tests instantiate
// it.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
mod supervisor;

// ── Platform-specific FibWriter ───────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod flush;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::FibWriter;

// The tests cover it on every platform.
#[cfg(any(not(target_os = "linux"), test))]
#[cfg_attr(target_os = "linux", allow(dead_code))]
mod stub;
#[cfg(not(target_os = "linux"))]
pub use stub::FibWriter;

// Used by the Linux adapter and the tests.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
mod owned;
pub use owned::{
    Change, Forwarding, OwnedRoute, RouteCount, RouteLedger, Unrecorded, is_unrecorded, unrecorded,
};

/// `(network, prefix_len)` pairs of `RTPROT_BGP` routes, by family. See
/// `FibWriter::bgp_routes`.
pub type BgpRoutes = (Vec<(Ipv4Addr, u8)>, Vec<(Ipv6Addr, u8)>);

// ── FibWrite trait ────────────────────────────────────────────────────────────

/// Capability to write routes into the kernel FIB.
///
/// Implemented by [`FibWriter`], which can be opened only on Linux. Callers that
/// accept `impl FibWrite` (or `W: FibWrite`) receive static dispatch —
/// the compiler monomorphises the call site and the vtable is never needed.
///
/// Async methods return `impl Future<Output = io::Result<()>> + Send + '_`
/// so that callers inside `tokio::spawn` blocks can `.await` them safely.
/// The `'_` lifetime ties the returned future to `&self`, which is necessary
/// for implementations (like the Linux backend) that borrow internal handles
/// across the await point.
///
/// Every method sets the state of the writer's route for one prefix: after a
/// successful call the kernel holds the writer's unicast route, its null route,
/// or neither, whatever the writer held before. Routes the writer did not add
/// are not touched; an install that one of them stands in the way of fails
/// with [`io::ErrorKind::AlreadyExists`]. After a failed install no route of
/// the writer's is in force for the prefix, so the caller has nothing to undo:
/// one the writer could not remove, after any call, it still owns and removes
/// on [`cleanup`](Self::cleanup). A caller may therefore skip operations that a
/// later one for the same prefix supersedes. A withdrawal removes the route of
/// either type; the two pairs of withdraw methods differ only in what the caller
/// meant.
pub trait FibWrite {
    /// Records, in one step, what the writes about to be made for these
    /// prefixes change. Each write records itself too; this saves their syncs.
    ///
    /// # Errors
    ///
    /// If nothing can be recorded ([`is_unrecorded`]). Writes would fail the
    /// same way and leave the kernel as it is.
    fn prepare(&self, changes: &[Change]) -> io::Result<()> {
        let _ = changes;
        Ok(())
    }

    /// Tries to make ownership recordable again after a write failed with
    /// [`is_unrecorded`].
    ///
    /// # Errors
    ///
    /// If it still cannot be.
    fn recover(&self) -> io::Result<()> {
        Ok(())
    }

    /// Whether a failed call left a route of the writer's that
    /// [`cleanup`](Self::cleanup) has still to remove.
    fn unfinished(&self) -> bool {
        false
    }

    /// Tries again to remove such routes, and returns the prefixes that now
    /// have none left.
    ///
    /// # Errors
    ///
    /// If a removal cannot be recorded ([`is_unrecorded`]). Other failures
    /// leave their route for the next call.
    fn cleanup(&self) -> impl Future<Output = io::Result<Vec<(IpAddr, u8)>>> + Send + '_ {
        std::future::ready(Ok(Vec::new()))
    }

    /// Every prefix the writer holds a route for, or may still have to remove
    /// one for (a [failed removal](Self::unfinished)), null routes included.
    ///
    /// A writer that does not track what it installs returns none.
    fn held_prefixes(&self) -> Vec<(IpAddr, u8)> {
        Vec::new()
    }

    /// How many routes the writer holds in the kernel, by family: every one it
    /// installed, null routes included, until it is removed. One it has [still
    /// to remove](Self::unfinished) counts.
    ///
    /// Cheap enough to ask after every write. A writer that does not track
    /// what it installs returns none.
    fn held_count(&self) -> RouteCount {
        RouteCount::default()
    }

    /// Install or replace an IPv4 prefix route via `next_hop`.
    fn install_v4(
        &self,
        dst: Ipv4Addr,
        prefix_len: u8,
        next_hop: ImmediateNextHop,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Remove the route for an IPv4 prefix, unicast or null.
    fn withdraw_v4(
        &self,
        dst: Ipv4Addr,
        prefix_len: u8,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Install or replace an IPv6 prefix route via `next_hop`, whose gateway
    /// must be IPv6.
    fn install_v6(
        &self,
        dst: Ipv6Addr,
        prefix_len: u8,
        next_hop: ImmediateNextHop,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Remove the route for an IPv6 prefix, unicast or null.
    fn withdraw_v6(
        &self,
        dst: Ipv6Addr,
        prefix_len: u8,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Install a kernel blackhole (null) route for an IPv4 prefix (RFC 7999).
    ///
    /// Uses `RTN_BLACKHOLE` — the kernel silently drops all matching packets.
    /// No gateway is needed.
    fn install_blackhole_v4(
        &self,
        dst: Ipv4Addr,
        prefix_len: u8,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Remove the route for an IPv4 prefix after a blackhole; as
    /// [`withdraw_v4`](Self::withdraw_v4).
    fn withdraw_blackhole_v4(
        &self,
        dst: Ipv4Addr,
        prefix_len: u8,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Install a kernel blackhole (null) route for an IPv6 prefix (RFC 7999).
    fn install_blackhole_v6(
        &self,
        dst: Ipv6Addr,
        prefix_len: u8,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;

    /// Remove the route for an IPv6 prefix after a blackhole; as
    /// [`withdraw_v6`](Self::withdraw_v6).
    fn withdraw_blackhole_v6(
        &self,
        dst: Ipv6Addr,
        prefix_len: u8,
    ) -> impl Future<Output = io::Result<()>> + Send + '_;
}

// ── FibSnapshot ──────────────────────────────────────────────────────────────

mod own;
pub use own::{NoNextHop, OwnAddresses};

mod route;
pub use route::{
    FibLookup, ImmediateNextHop, InterfaceIndex, Ipv4Prefix, Ipv6Prefix, KernelRouteV4,
    KernelRouteV6, MultipathLeg, NextHopPath, NextHopV4, NextHopV6, PrefixError, RTN_UNICAST,
    RTPROT_BGP, RejectKind, Resolution, ResolvingRoute, RouteKind, RoutePreference, RouteSlotV4,
    RouteSlotV6, TableId,
};
// `Position` is used only by the Linux adapter and the tests.
#[cfg_attr(not(any(target_os = "linux", test)), allow(unused_imports))]
pub(crate) use route::{Position, RouteMirror};

/// `RT_SCOPE_LINK` in `<linux/rtnetlink.h>`; smaller values are wider scopes.
const RT_SCOPE_LINK: u8 = 253;

/// Returns `true` if `addr` is a link-local IPv6 address (`fe80::/10`).
///
/// Link-local addresses are always on-link and are not stored in the main
/// routing table, so they must be handled explicitly rather than via LPM.
fn is_link_local_v6(addr: Ipv6Addr) -> bool {
    let o = addr.octets();
    o[0] == 0xfe && (o[1] & 0xc0) == 0x80
}

/// In-memory copy of the kernel routing table.
///
/// Updated by [`KernelFib`] under a write lock; read concurrently by
/// [`KernelOracle`] instances in the decision process.
///
/// # Route identity
///
/// A destination prefix does **not** identify a kernel route: Linux keeps
/// several routes per prefix, distinguished by table, priority (metric),
/// IPv4 TOS, IPv6 source prefix and next hop. The snapshot stores each route
/// under its full kernel identity ([`KernelRouteV4`], [`KernelRouteV6`]), so
/// adding a backup route never overwrites the primary and deleting one route
/// leaves the others in place. See the `route` module docs for the kernel
/// source this follows.
///
/// Every kernel route in the tracked table(s) is mirrored, including BGP and
/// `local`-type routes, because an `NLM_F_REPLACE` displaces whichever route
/// is first in its slot. Only *tracked* routes (unicast, blackhole,
/// unreachable, prohibit or throw, not `RTPROT_BGP`) are used for lookups, listed by [`routes_v4`](Self::routes_v4) /
/// [`routes_v6`](Self::routes_v6), or signal a change; the rest are stored as
/// an identity hash only.
///
/// # Lookup
///
/// Reachability queries use longest-prefix match. Among the routes for the
/// longest matching prefix, the one with the lowest priority wins, as in the
/// kernel; for IPv6, routes of that priority are then ranked by router
/// preference ([`RoutePreference`]). IPv4 routes with a non-zero TOS and IPv6
/// routes with a source prefix are kept but never selected, because a
/// best-effort lookup from an unspecified source cannot match them.
///
/// The selected route's [`RouteKind`] then decides the outcome
/// ([`FibLookup`]). Only a unicast route makes the destination reachable; its
/// priority is returned as the IGP metric for the RFC 4271 §9.1.2.2 step 8
/// tiebreaker. A `blackhole`, `unreachable`, `prohibit` or `throw` route
/// makes every destination it covers unreachable, even when a shorter unicast
/// route also covers them, because the kernel does not fall back to a shorter
/// prefix once a negative route is selected. See the `route` module docs for
/// the kernel source and for how `throw` is treated.
///
/// # The host's own addresses
///
/// The kernel's routes to the host itself are mirrored from table `local` as
/// well as from the tracked table ([`own_addresses`](Self::own_addresses)).
/// They resolve nothing: a lookup answers for the tracked table alone, so an
/// address of the host's inside a connected subnet is reachable through that
/// subnet. Refusing it as a next hop is up to the caller.
///
/// Equality compares the routes only, not the [`generation`](Self::generation).
#[derive(Debug, Default, Clone)]
pub struct FibSnapshot {
    pub(crate) v4: RouteMirror<KernelRouteV4>,
    pub(crate) v6: RouteMirror<KernelRouteV6>,
    /// Table `local`, where it is not the tracked table: for the host's own
    /// addresses only, never for a lookup.
    pub(crate) local_v4: RouteMirror<KernelRouteV4>,
    pub(crate) local_v6: RouteMirror<KernelRouteV6>,
    /// Raised by every change that can alter a lookup, under the same write
    /// lock as the change itself.
    pub(crate) generation: u64,
}

impl PartialEq for FibSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.v4 == other.v4
            && self.v6 == other.v6
            && self.local_v4 == other.local_v4
            && self.local_v6 == other.local_v6
    }
}

impl FibSnapshot {
    /// Creates an empty snapshot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many changes to tracked routes or own addresses this snapshot has seen: raised,
    /// under the write lock, by every change that is then signalled on the
    /// change channel, and never lowered. A lookup made at one generation
    /// answers as every other lookup made at it does.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Records a change to tracked routes or own addresses.
    pub(crate) fn bump(&mut self) {
        self.generation += 1;
    }

    /// Whether both snapshots hold the same tracked routes and own addresses,
    /// so every query gives the same answer. Other routes are ignored.
    pub(crate) fn same_tracked(&self, other: &Self) -> bool {
        self.v4.same_tracked(&other.v4)
            && self.v6.same_tracked(&other.v6)
            && self.local_v4.same_tracked(&other.local_v4)
            && self.local_v6.same_tracked(&other.local_v6)
    }

    fn own_v4(&self) -> impl Iterator<Item = Ipv4Prefix> {
        let slots = self.v4.local_slots().chain(self.local_v4.local_slots());
        slots.map(|slot| slot.dst)
    }

    fn own_v6(&self) -> impl Iterator<Item = Ipv6Prefix> {
        let slots = self.v6.local_slots().chain(self.local_v6.local_slots());
        slots.map(|slot| slot.dst)
    }

    /// The addresses that are this host's own, as they are now.
    #[must_use]
    pub fn own_addresses(&self) -> OwnAddresses {
        OwnAddresses::new(self.own_v4(), self.own_v6())
    }

    /// [`OwnAddresses::contains`] on [`own_addresses`](Self::own_addresses),
    /// without collecting them.
    #[must_use]
    pub fn is_own_address(&self, addr: IpAddr) -> bool {
        own::identifies_one_host(addr)
            && match addr {
                IpAddr::V4(a) => self.own_v4().any(|p| p.contains(a)),
                IpAddr::V6(a) => self.own_v6().any(|p| p.contains(a)),
            }
    }

    /// Every tracked IPv4 route, in kernel order within each slot (slots in no
    /// particular order).
    pub fn routes_v4(&self) -> impl Iterator<Item = &KernelRouteV4> {
        self.v4.iter()
    }

    /// Every tracked IPv6 route, in kernel order within each slot (slots in no
    /// particular order).
    pub fn routes_v6(&self) -> impl Iterator<Item = &KernelRouteV6> {
        self.v6.iter()
    }

    /// How the kernel's lookup for best-effort IPv4 traffic to `addr` ends.
    #[must_use]
    pub fn lookup_v4(&self, addr: Ipv4Addr) -> FibLookup<'_, KernelRouteV4> {
        self.v4.resolve(addr)
    }

    /// How the kernel's lookup for IPv6 traffic to `addr` from an unspecified
    /// source ends. Link-local addresses are not special-cased here.
    #[must_use]
    pub fn lookup_v6(&self, addr: Ipv6Addr) -> FibLookup<'_, KernelRouteV6> {
        self.v6.resolve(addr)
    }

    /// The unicast IPv4 route the kernel would forward best-effort traffic to
    /// `addr` along, or `None` if the lookup ends in no route or a negative
    /// route.
    #[must_use]
    pub fn route_to_v4(&self, addr: Ipv4Addr) -> Option<&KernelRouteV4> {
        self.lookup_v4(addr).forwarding()
    }

    /// The unicast IPv6 route the kernel would forward traffic to `addr` from
    /// an unspecified source along, or `None` if the lookup ends in no route
    /// or a negative route. Link-local addresses are not special-cased here.
    #[must_use]
    pub fn route_to_v6(&self, addr: Ipv6Addr) -> Option<&KernelRouteV6> {
        self.lookup_v6(addr).forwarding()
    }

    /// Returns `true` if the lookup for `addr` ends in a unicast IPv4 route.
    #[must_use]
    pub fn is_v4_reachable(&self, addr: Ipv4Addr) -> bool {
        self.lookup_v4(addr).is_reachable()
    }

    /// Returns the priority of the unicast IPv4 route the kernel would use for
    /// `addr`, or `None` if `addr` is not reachable.
    #[must_use]
    pub fn igp_metric_v4(&self, addr: Ipv4Addr) -> Option<u32> {
        self.route_to_v4(addr).map(|r| r.slot.priority)
    }

    /// Returns `true` if the lookup for `addr` ends in a unicast IPv6 route.
    ///
    /// A link-local address (`fe80::/10`) that no route covers is considered
    /// reachable: it is on-link by definition, and this lookup has no output
    /// interface to find the per-interface `fe80::/64` route with. The
    /// fallback applies only when the lookup finds **no** route. A negative
    /// route that covers the address is honoured like anywhere else, since the
    /// kernel rejects that traffic too (`RTM_GETROUTE` for an address beneath
    /// a `prohibit` route answers `EACCES`).
    #[must_use]
    pub fn is_v6_reachable(&self, addr: Ipv6Addr) -> bool {
        match self.lookup_v6(addr) {
            FibLookup::Forward(_) => true,
            FibLookup::Reject { .. } | FibLookup::Throw(_) => false,
            FibLookup::NoRoute => is_link_local_v6(addr),
        }
    }

    /// Returns the priority of the unicast IPv6 route the kernel would use for
    /// `addr`, or `None` if `addr` is not reachable through a route.
    #[must_use]
    pub fn igp_metric_v6(&self, addr: Ipv6Addr) -> Option<u32> {
        self.route_to_v6(addr).map(|r| r.slot.priority)
    }

    /// The immediate next hop towards `addr` (RFC 4271 §5.1.3), or `None` when
    /// `addr` is not reachable.
    ///
    /// One lookup is enough for the recursion the RFC describes: the kernel
    /// accepts a route only with a gateway that is on its interface (or marked
    /// `onlink`), so the resolving route's gateway is already immediate. Of an
    /// IPv4 multipath route the first leg is used ("selecting one entry if
    /// multiple entries of equal cost exist"). A route through a nexthop object
    /// does not say where it forwards, so `addr` itself is returned, which the
    /// kernel refuses unless it is on a link.
    #[must_use]
    pub fn resolve_v4(&self, addr: Ipv4Addr) -> Option<Resolution> {
        let route = self.route_to_v4(addr)?;
        let matched_len = route.slot.dst.prefix_len();
        let resolving = ResolvingRoute {
            table: route.slot.table,
            priority: route.slot.priority,
        };
        let target = IpAddr::V4(addr);
        let path = match &route.next_hop {
            NextHopV4::Path(path) => Some(*path),
            NextHopV4::Multipath(legs) => legs.first().map(|leg| leg.path),
            NextHopV4::Object(_) => None,
        };
        let Some(path) = path else {
            return Some(Resolution {
                next_hop: ImmediateNextHop::direct(target),
                matched_len,
                attached: false,
                route: Some(resolving),
            });
        };
        let mut resolution = Resolution::through(target, path, matched_len, resolving);
        // The kernel looks for a gateway only among routes of link scope, so
        // one on a device route of wider scope has to be declared on-link.
        if resolution.attached && route.scope < RT_SCOPE_LINK {
            resolution.next_hop.onlink = true;
        }
        Some(resolution)
    }

    /// IPv6 counterpart of [`resolve_v4`](Self::resolve_v4).
    ///
    /// A link-local address is its own immediate next hop. No interface is
    /// named for it: every interface has an `fe80::/64` route, so the table
    /// cannot say which one the address is on.
    #[must_use]
    pub fn resolve_v6(&self, addr: Ipv6Addr) -> Option<Resolution> {
        if !self.is_v6_reachable(addr) {
            return None;
        }
        let route = self.route_to_v6(addr);
        let matched_len = route.map_or(0, |r| r.slot.dst.prefix_len());
        let resolving = route.map(|r| ResolvingRoute {
            table: r.slot.table,
            priority: r.slot.priority,
        });
        let target = IpAddr::V6(addr);
        let as_is = |attached| Resolution {
            next_hop: ImmediateNextHop::direct(target),
            matched_len,
            attached,
            route: resolving,
        };
        if is_link_local_v6(addr) {
            return Some(as_is(true));
        }
        Some(match (route?.next_hop, resolving?) {
            (NextHopV6::Path(path), resolving) => {
                Resolution::through(target, path, matched_len, resolving)
            }
            (NextHopV6::Object(_), _) => as_is(false),
        })
    }

    /// [`resolve_v4`](Self::resolve_v4) for a route to be installed, which may
    /// not have this host as its next hop.
    ///
    /// RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as
    /// the next hop." That holds for `addr`, and for the gateway a resolving
    /// route names, which is the next hop the installed route would have.
    /// Linux refuses such a gateway for an IPv6 route and accepts it for an
    /// IPv4 one, since it looks the gateway up in the route's own table, where
    /// it is in a connected subnet (`fib_check_nh_v4_gw`).
    ///
    /// # Errors
    ///
    /// Why no route can be installed through `addr`.
    pub fn next_hop_v4(&self, addr: Ipv4Addr) -> Result<Resolution, NoNextHop> {
        self.not_this_host(addr.into(), self.resolve_v4(addr))
    }

    /// IPv6 counterpart of [`next_hop_v4`](Self::next_hop_v4).
    ///
    /// # Errors
    ///
    /// Why no route can be installed through `addr`.
    pub fn next_hop_v6(&self, addr: Ipv6Addr) -> Result<Resolution, NoNextHop> {
        self.not_this_host(addr.into(), self.resolve_v6(addr))
    }

    fn not_this_host(
        &self,
        addr: IpAddr,
        resolution: Option<Resolution>,
    ) -> Result<Resolution, NoNextHop> {
        if self.is_own_address(addr) {
            return Err(NoNextHop::ThisHost);
        }
        let resolution = resolution.ok_or(NoNextHop::Unresolved)?;
        if self.is_own_address(resolution.next_hop.gateway) {
            return Err(NoNextHop::ThisHost);
        }
        Ok(resolution)
    }
}

// ── KernelOracle ─────────────────────────────────────────────────────────────

/// A handle into a [`FibSnapshot`] for next-hop reachability queries.
///
/// Cheap to clone — shares the `Arc<RwLock<FibSnapshot>>` with
/// [`KernelFib`]. The daemon wraps this in its `NextHopOracle` impl.
///
/// Queries answer from the current snapshot whatever its
/// [`health`](Self::health): stale but flagged, never refused (see
/// [`SnapshotHealth`]).
///
/// See `ironbgpd::fib::KernelOracle` for the `NextHopOracle` impl.
#[derive(Clone)]
pub struct KernelOracle {
    pub(crate) snapshot: Arc<RwLock<FibSnapshot>>,
    pub(crate) status: watch::Receiver<FibStatus>,
}

impl KernelOracle {
    /// Whether the snapshot behind this oracle currently mirrors the kernel.
    #[must_use]
    pub fn health(&self) -> SnapshotHealth {
        self.status.borrow().health()
    }

    /// The snapshot's health and loss / resync counters.
    #[must_use]
    pub fn status(&self) -> FibStatus {
        *self.status.borrow()
    }

    /// Returns `true` if `addr` is reachable according to the live snapshot.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned (another thread panicked
    /// while holding the write lock — an unrecoverable state).
    #[must_use]
    pub fn is_v4_reachable(&self, addr: Ipv4Addr) -> bool {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .is_v4_reachable(addr)
    }

    /// Returns the IGP metric for `addr`, if known.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn igp_metric_v4(&self, addr: Ipv4Addr) -> Option<u32> {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .igp_metric_v4(addr)
    }

    /// Returns `true` if `addr` is reachable according to the live snapshot.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn is_v6_reachable(&self, addr: Ipv6Addr) -> bool {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .is_v6_reachable(addr)
    }

    /// Returns the IGP metric for `addr`, if known.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn igp_metric_v6(&self, addr: Ipv6Addr) -> Option<u32> {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .igp_metric_v6(addr)
    }

    /// [`FibSnapshot::generation`] of the live snapshot.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .generation()
    }

    /// [`FibSnapshot::own_addresses`] of the live snapshot. A change of them
    /// is signalled like a change of the routes.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn own_addresses(&self) -> OwnAddresses {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .own_addresses()
    }

    /// [`FibSnapshot::next_hop_v4`] on the live snapshot.
    ///
    /// # Errors
    ///
    /// Why no route can be installed through `addr`.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    pub fn next_hop_v4(&self, addr: Ipv4Addr) -> Result<Resolution, NoNextHop> {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .next_hop_v4(addr)
    }

    /// [`FibSnapshot::next_hop_v6`] on the live snapshot.
    ///
    /// # Errors
    ///
    /// Why no route can be installed through `addr`.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    pub fn next_hop_v6(&self, addr: Ipv6Addr) -> Result<Resolution, NoNextHop> {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .next_hop_v6(addr)
    }

    /// [`FibSnapshot::resolve_v4`] on the live snapshot.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn resolve_v4(&self, addr: Ipv4Addr) -> Option<Resolution> {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .resolve_v4(addr)
    }

    /// [`FibSnapshot::resolve_v6`] on the live snapshot.
    ///
    /// # Panics
    ///
    /// Panics if the `FibSnapshot` `RwLock` is poisoned.
    #[must_use]
    pub fn resolve_v6(&self, addr: Ipv6Addr) -> Option<Resolution> {
        self.snapshot
            .read()
            .expect("FibSnapshot RwLock poisoned")
            .resolve_v6(addr)
    }
}

// ── KernelFib ────────────────────────────────────────────────────────────────

/// The main routing table, populated by connected routes, static routes and,
/// by default, installed BGP routes.
///
/// [`KernelFib`] takes the table next hops are resolved against and
/// [`FibWriter`] the table routes are installed into; they need not be the same.
/// To either, `0` means all tables.
pub const RT_TABLE_MAIN: u32 = 254;

/// The kernel's own table of the host's addresses.
#[cfg(target_os = "linux")]
pub(crate) const RT_TABLE_LOCAL: u32 = 255;

/// Background subscriber that keeps a [`FibSnapshot`] current via netlink.
///
/// # Usage
///
/// ```ignore
/// let (fib, change_rx) = KernelFib::new(RT_TABLE_MAIN);
/// let oracle = fib.oracle();              // share with decision process
/// let mut status = fib.status();          // health and counters
/// tokio::spawn(fib.spawn());              // starts the supervised event loop
/// // change_rx fires whenever the FIB changes
/// status.wait_for(|s| s.health().is_ready()).await?;
/// ```
pub struct KernelFib {
    pub(crate) shared: supervisor::Shared,
    pub(crate) status_rx: watch::Receiver<FibStatus>,
    pub(crate) table: u32,
    pub(crate) backoff: ResyncBackoff,
    pub(crate) dump_timeout: DumpTimeout,
    pub(crate) check_interval: CheckInterval,
    pub(crate) receive_buffer: Option<NonZeroU32>,
}

impl KernelFib {
    /// Creates a `KernelFib` for the given routing `table` with the default
    /// [`ResyncBackoff`] and the system's default socket receive buffer.
    ///
    /// Returns the `KernelFib` and a `watch::Receiver` that fires whenever the
    /// FIB snapshot changes. The receiver can be cloned and shared with any
    /// component that needs to react to FIB changes (e.g. the BGP decision
    /// process to re-evaluate next-hop reachability).
    ///
    /// Call [`oracle`][`KernelFib::oracle`] to obtain a [`KernelOracle`] before
    /// calling [`spawn`][`KernelFib::spawn`] (spawning consumes `self`).
    #[must_use]
    pub fn new(table: u32) -> (Self, watch::Receiver<()>) {
        Self::builder(table).build()
    }

    /// Starts a [`KernelFibBuilder`] for the given routing `table`.
    pub fn builder(table: u32) -> KernelFibBuilder {
        KernelFibBuilder {
            table,
            backoff: ResyncBackoff::DEFAULT,
            dump_timeout: DumpTimeout::DEFAULT,
            check_interval: CheckInterval::DEFAULT,
            receive_buffer: None,
        }
    }

    /// Returns a [`KernelOracle`] backed by this FIB's live snapshot.
    ///
    /// Create all oracles before calling `spawn`, since `spawn` consumes `self`.
    #[must_use]
    pub fn oracle(&self) -> KernelOracle {
        KernelOracle {
            snapshot: self.shared.snapshot.clone(),
            status: self.status_rx.clone(),
        }
    }

    /// Returns a receiver for the snapshot's [`FibStatus`]. It starts at
    /// [`SnapshotHealth::Starting`] and changes on every health transition and
    /// every completed resynchronization.
    #[must_use]
    pub fn status(&self) -> watch::Receiver<FibStatus> {
        self.status_rx.clone()
    }

    /// Returns a direct handle to the shared snapshot (for testing).
    #[must_use]
    pub fn snapshot(&self) -> Arc<RwLock<FibSnapshot>> {
        self.shared.snapshot.clone()
    }

    /// Loads a table of attached subnets as the first complete read of the
    /// kernel's would, for a test that has no kernel table to rely on.
    ///
    /// # Panics
    ///
    /// Panics if a prefix length is out of range.
    #[cfg(any(test, feature = "test-util"))]
    pub fn load_attached(&self, v4: &[(Ipv4Addr, u8)], v6: &[(Ipv6Addr, u8)]) {
        const RTPROT_KERNEL: u8 = 2;
        const RT_SCOPE_LINK: u8 = 253;
        let path = NextHopPath {
            gateway: None,
            oif: NonZeroU32::new(1),
            onlink: false,
        };
        let table = TableId::new(self.table).unwrap_or(TableId::MAIN);
        let mut fresh = FibSnapshot::new();
        for &(addr, len) in v4 {
            let route = KernelRouteV4 {
                slot: RouteSlotV4 {
                    table,
                    dst: Ipv4Prefix::new(addr, len).expect("prefix length"),
                    tos: 0,
                    priority: 0,
                },
                kind: RTN_UNICAST,
                protocol: RTPROT_KERNEL,
                scope: RT_SCOPE_LINK,
                prefsrc: None,
                next_hop: NextHopV4::Path(path),
            };
            fresh.v4.insert(route, Position::Back);
        }
        for &(addr, len) in v6 {
            let route = KernelRouteV6 {
                slot: RouteSlotV6 {
                    table,
                    dst: Ipv6Prefix::new(addr, len).expect("prefix length"),
                    src: Ipv6Prefix::new(Ipv6Addr::UNSPECIFIED, 0).expect("::/0"),
                    priority: 256,
                },
                kind: RTN_UNICAST,
                protocol: RTPROT_KERNEL,
                protocol_inferred: false,
                preference: RoutePreference::default(),
                next_hop: NextHopV6::Path(path),
            };
            fresh.v6.insert(route, Position::Back);
        }
        self.shared.install(fresh);
        self.shared.ready();
    }

    /// Runs the supervised netlink event loop. Drop or abort the future to
    /// stop it.
    ///
    /// On Linux: opens a socket subscribed to IPv4 and IPv6 route
    /// notifications, dumps the kernel FIB into the snapshot, then applies
    /// `RTM_NEWROUTE` and `RTM_DELROUTE` events indefinitely, notifying
    /// watchers on each change. Losses, connection failures and bad dumps are
    /// recovered from as described in [Recovery](self#recovery) and reported
    /// through [`status`](Self::status).
    ///
    /// On non-Linux: returns `Ok(())` immediately (no-op stub for development
    /// builds); the status stays [`SnapshotHealth::Starting`].
    ///
    /// # Errors
    ///
    /// Returns `Err` only if the **first** netlink socket cannot be opened or
    /// subscribed, which means this process cannot use netlink at all; the
    /// status is then [`DegradedCause::ConnectFailed`]. Once running it never
    /// returns: every later failure, including the initial dump, is retried
    /// with [`ResyncBackoff`] delays.
    // async is needed for the Linux branch (which awaits the route dump and event
    // loop). On non-Linux builds the body has no await points; the allow keeps
    // the API surface uniform across platforms.
    #[allow(clippy::unused_async)]
    pub async fn spawn(self) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let source = linux::NetlinkSource::new(self.table, self.receive_buffer);
            let pacing = supervisor::Pacing {
                backoff: self.backoff,
                dump_timeout: self.dump_timeout,
                check_interval: self.check_interval,
            };
            Err(supervisor::supervise(source, self.shared, pacing).await)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                self.shared,
                self.table,
                self.backoff,
                self.dump_timeout,
                self.check_interval,
                self.receive_buffer,
            );
            Ok(())
        }
    }
}

/// Configures a [`KernelFib`]. Created by [`KernelFib::builder`].
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct KernelFibBuilder {
    table: u32,
    backoff: ResyncBackoff,
    dump_timeout: DumpTimeout,
    check_interval: CheckInterval,
    receive_buffer: Option<NonZeroU32>,
}

impl KernelFibBuilder {
    /// The delays between resynchronization and reconnection attempts.
    /// Defaults to [`ResyncBackoff::DEFAULT`].
    pub fn resync_backoff(mut self, backoff: ResyncBackoff) -> Self {
        self.backoff = backoff;
        self
    }

    /// The longest one family's route dump may take before the connection is
    /// replaced. Defaults to [`DumpTimeout::DEFAULT`].
    pub fn dump_timeout(mut self, timeout: DumpTimeout) -> Self {
        self.dump_timeout = timeout;
        self
    }

    /// How often the snapshot is compared with the kernel's table while
    /// nothing says it is stale. Defaults to [`CheckInterval::DEFAULT`].
    pub fn check_interval(mut self, interval: CheckInterval) -> Self {
        self.check_interval = interval;
        self
    }

    /// Sets `SO_RCVBUF` on the notification socket, in bytes.
    ///
    /// A larger buffer makes `ENOBUFS` overruns rarer during bursts of route
    /// changes. socket(7): the kernel doubles the value, the result is capped
    /// by `/proc/sys/net/core/rmem_max`, and the default comes from
    /// `/proc/sys/net/core/rmem_default` (used when this is not called).
    /// Failing to set it fails the connection attempt.
    pub fn receive_buffer(mut self, bytes: NonZeroU32) -> Self {
        self.receive_buffer = Some(bytes);
        self
    }

    /// Builds the `KernelFib` and a receiver that fires whenever the snapshot
    /// changes (see [`KernelFib::new`]).
    #[must_use]
    pub fn build(self) -> (KernelFib, watch::Receiver<()>) {
        let (shared, change_rx, status_rx) = supervisor::Shared::new();
        (
            KernelFib {
                shared,
                status_rx,
                table: self.table,
                backoff: self.backoff,
                dump_timeout: self.dump_timeout,
                check_interval: self.check_interval,
                receive_buffer: self.receive_buffer,
            },
            change_rx,
        )
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A unicast route in the main table with no TOS, source or gateway.
    pub(crate) fn r4(network: &str, prefix_len: u8, metric: u32) -> KernelRouteV4 {
        KernelRouteV4 {
            slot: RouteSlotV4 {
                table: TableId::MAIN,
                dst: Ipv4Prefix::new(network.parse().unwrap(), prefix_len).unwrap(),
                tos: 0,
                priority: metric,
            },
            kind: RTN_UNICAST,
            protocol: 3, // RTPROT_BOOT, what `ip route add` uses
            scope: 0,
            prefsrc: None,
            next_hop: NextHopV4::Path(NextHopPath {
                gateway: None,
                oif: None,
                onlink: false,
            }),
        }
    }

    /// IPv6 counterpart of [`r4`].
    pub(crate) fn r6(network: &str, prefix_len: u8, metric: u32) -> KernelRouteV6 {
        KernelRouteV6 {
            slot: RouteSlotV6 {
                table: TableId::MAIN,
                dst: Ipv6Prefix::new(network.parse().unwrap(), prefix_len).unwrap(),
                src: Ipv6Prefix::DEFAULT,
                priority: metric,
            },
            kind: RTN_UNICAST,
            protocol: 3,
            protocol_inferred: false,
            preference: RoutePreference::Medium,
            next_hop: NextHopV6::Path(NextHopPath {
                gateway: None,
                oif: None,
                onlink: false,
            }),
        }
    }

    fn snap_with_v4(entries: &[(&str, u8, u32)]) -> FibSnapshot {
        let mut snap = FibSnapshot::new();
        for &(network, prefix_len, metric) in entries {
            snap.v4
                .insert(r4(network, prefix_len, metric), Position::Back);
        }
        snap
    }

    fn snap_with_v6(entries: &[(&str, u8, u32)]) -> FibSnapshot {
        let mut snap = FibSnapshot::new();
        for &(network, prefix_len, metric) in entries {
            snap.v6
                .insert(r6(network, prefix_len, metric), Position::Back);
        }
        snap
    }

    // ── FibSnapshot reachability ──────────────────────────────────────────────

    #[test]
    fn empty_snapshot_nothing_reachable() {
        let snap = FibSnapshot::new();
        assert!(!snap.is_v4_reachable("192.0.2.1".parse().unwrap()));
        assert!(!snap.is_v6_reachable("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn exact_host_route_matches() {
        let snap = snap_with_v4(&[("192.0.2.1", 32, 10)]);
        assert!(snap.is_v4_reachable("192.0.2.1".parse().unwrap()));
        assert!(!snap.is_v4_reachable("192.0.2.2".parse().unwrap()));
    }

    #[test]
    fn subnet_route_matches_all_hosts_in_range() {
        let snap = snap_with_v4(&[("10.0.0.0", 8, 100)]);
        assert!(snap.is_v4_reachable("10.1.2.3".parse().unwrap()));
        assert!(snap.is_v4_reachable("10.255.255.255".parse().unwrap()));
        assert!(!snap.is_v4_reachable("11.0.0.1".parse().unwrap()));
    }

    // ── Immediate next hop (RFC 4271 §5.1.3) ─────────────────────────────────

    fn in_main(priority: u32) -> ResolvingRoute {
        ResolvingRoute {
            table: TableId::MAIN,
            priority,
        }
    }

    /// A device route of wider than link scope, as some routing daemons add:
    /// its subnet is attached, but the kernel needs `onlink` to accept it.
    #[test]
    fn a_universe_scope_device_route_is_attached_and_needs_onlink() {
        for (scope, onlink) in [(0, true), (200, true), (253, false)] {
            let mut route = r4("10.0.0.0", 24, 7);
            route.scope = scope;
            route.next_hop = NextHopV4::Path(through(None, 3));
            let mut snap = FibSnapshot::new();
            snap.v4.insert(route, Position::Back);
            let resolution = snap.resolve_v4("10.0.0.2".parse().unwrap()).unwrap();
            assert!(resolution.attached);
            assert_eq!(resolution.next_hop.onlink, onlink, "scope {scope}");
            assert_eq!(resolution.route, Some(in_main(7)));
        }
    }

    fn through(gateway: Option<&str>, oif: u32) -> NextHopPath {
        NextHopPath {
            gateway: gateway.map(|g| g.parse().unwrap()),
            oif: std::num::NonZeroU32::new(oif),
            onlink: false,
        }
    }

    fn immediate(gateway: &str, oif: u32) -> ImmediateNextHop {
        ImmediateNextHop {
            gateway: gateway.parse().unwrap(),
            interface: InterfaceIndex::new(oif),
            onlink: false,
        }
    }

    fn snapshot_with_paths(routes: &[(&str, u8, NextHopPath)]) -> FibSnapshot {
        let mut snap = FibSnapshot::new();
        for &(network, len, path) in routes {
            let mut route = r4(network, len, 0);
            if path.gateway.is_none() {
                route.scope = RT_SCOPE_LINK; // as a connected route has
            }
            route.next_hop = NextHopV4::Path(path);
            snap.v4.insert(route, Position::Back);
        }
        snap
    }

    #[test]
    fn an_attached_subnet_makes_next_hop_its_own_immediate_next_hop() {
        // §5.1.3: "If the entry specifies an attached subnet, but does not
        // specify a next-hop address, then the address in the NEXT_HOP
        // attribute SHOULD be used as the immediate next-hop address."
        let snap = snapshot_with_paths(&[("10.0.0.0", 24, through(None, 3))]);
        assert_eq!(
            snap.resolve_v4("10.0.0.2".parse().unwrap()),
            Some(Resolution {
                next_hop: immediate("10.0.0.2", 3),
                matched_len: 24,
                attached: true,
                route: Some(in_main(0)),
            })
        );
    }

    #[test]
    fn a_gateway_route_supplies_the_immediate_next_hop() {
        // §5.1.3: "If the entry also specifies the next-hop address, this
        // address SHOULD be used as the immediate next-hop address". §9.1.2.1:
        // "only the longest matching route SHOULD be considered".
        let snap = snapshot_with_paths(&[
            ("0.0.0.0", 0, through(Some("10.0.0.1"), 2)),
            ("192.0.2.0", 24, through(Some("10.0.0.9"), 3)),
        ]);
        assert_eq!(
            snap.resolve_v4("192.0.2.10".parse().unwrap()),
            Some(Resolution {
                next_hop: immediate("10.0.0.9", 3),
                matched_len: 24,
                attached: false,
                route: Some(in_main(0)),
            })
        );
        // §9.1.2.1: unresolvable only when "the Routing Table contains no route
        // matching" the NEXT_HOP, so a default route resolves any other.
        assert_eq!(
            snap.resolve_v4("203.0.113.1".parse().unwrap()),
            Some(Resolution {
                next_hop: immediate("10.0.0.1", 2),
                matched_len: 0,
                attached: false,
                route: Some(in_main(0)),
            })
        );
    }

    /// §5.1.3: "A BGP speaker SHALL NOT install a route with itself as the next
    /// hop." In both families, for `NEXT_HOP` itself (inside a connected
    /// subnet, or on a loopback interface and covered by a default route) and
    /// for the gateway its route goes through; and only while the address is
    /// the host's.
    #[test]
    fn this_host_is_never_a_next_hop_to_install() {
        const LOCAL: u8 = 2; // RTN_LOCAL
        let table = TableId::new(255).unwrap();
        let mut snap = snapshot_with_paths(&[
            ("10.0.0.0", 24, through(None, 3)),
            ("0.0.0.0", 0, through(Some("10.0.0.2"), 3)),
            ("198.51.100.0", 24, through(Some("10.0.0.1"), 3)),
        ]);
        for (network, len, gateway) in [
            ("2001:db8::", 64, None),
            ("::", 0, Some("2001:db8::2")),
            ("2001:db8:9::", 48, Some("2001:db8::1")),
        ] {
            let mut route = r6(network, len, 0);
            route.next_hop = NextHopV6::Path(through(gateway, 3));
            snap.v6.insert(route, Position::Back);
        }
        let v4 = |s: &FibSnapshot, a: &str| s.next_hop_v4(a.parse().unwrap());
        let v6 = |s: &FibSnapshot, a: &str| s.next_hop_v6(a.parse().unwrap());
        // The connected address, the loopback one, one behind the connected.
        let own = [
            ("10.0.0.1", "2001:db8::1"),
            ("203.0.113.1", "2001:db8:f::1"),
            ("198.51.100.9", "2001:db8:9::9"),
        ];
        for (a4, a6) in own {
            assert!(v4(&snap, a4).is_ok(), "control: {a4}");
            assert!(v6(&snap, a6).is_ok(), "control: {a6}");
        }
        let mut assigned = (Vec::new(), Vec::new());
        for (a4, a6) in &own[..2] {
            let mut a = r4(a4, 32, 0);
            (a.kind, a.slot.table) = (LOCAL, table);
            snap.local_v4.insert(a.clone(), Position::Back);
            assigned.0.push(a);
            let mut a = r6(a6, 128, 0);
            (a.kind, a.slot.table) = (LOCAL, table);
            snap.local_v6.insert(a.clone(), Position::Back);
            assigned.1.push(a);
        }
        for (a4, a6) in own {
            assert_eq!(v4(&snap, a4), Err(NoNextHop::ThisHost));
            assert_eq!(v6(&snap, a6), Err(NoNextHop::ThisHost));
        }
        // A neighbour in the same subnets is what it was.
        assert_eq!(
            v4(&snap, "10.0.0.2").unwrap().next_hop,
            immediate("10.0.0.2", 3)
        );
        assert_eq!(
            v6(&snap, "2001:db8::2").unwrap().next_hop,
            immediate("2001:db8::2", 3)
        );
        assert_eq!(
            v4(&FibSnapshot::new(), "10.0.0.1"),
            Err(NoNextHop::Unresolved)
        );

        for (a, b) in assigned.0.iter().zip(&assigned.1) {
            assert!(snap.local_v4.remove(a) && snap.local_v6.remove(b));
        }
        for (a4, a6) in own {
            assert!(v4(&snap, a4).is_ok(), "removed: {a4}");
            assert!(v6(&snap, a6).is_ok(), "removed: {a6}");
        }
    }

    #[test]
    fn a_multipath_route_supplies_its_first_leg() {
        // §5.1.3: "selecting one entry if multiple entries of equal cost exist".
        let mut route = r4("192.0.2.0", 24, 0);
        route.next_hop = NextHopV4::Multipath(
            [("10.0.0.8", 4), ("10.0.0.9", 5)]
                .map(|(gateway, oif)| MultipathLeg {
                    path: through(Some(gateway), oif),
                    hops: 0,
                })
                .into(),
        );
        let mut snap = FibSnapshot::new();
        snap.v4.insert(route, Position::Back);
        assert_eq!(
            snap.resolve_v4("192.0.2.10".parse().unwrap())
                .map(|r| r.next_hop),
            Some(immediate("10.0.0.8", 4))
        );
    }

    #[test]
    fn a_nexthop_object_leaves_next_hop_as_it_is() {
        let mut route = r4("192.0.2.0", 24, 0);
        route.next_hop = NextHopV4::Object(7);
        let mut snap = FibSnapshot::new();
        snap.v4.insert(route, Position::Back);
        let resolution = snap.resolve_v4("192.0.2.10".parse().unwrap()).unwrap();
        assert_eq!(
            resolution.next_hop,
            ImmediateNextHop::direct("192.0.2.10".parse().unwrap())
        );
        assert!(!resolution.attached);
    }

    #[test]
    fn an_unreachable_address_has_no_immediate_next_hop() {
        // §9.1.2.1: no matching route, and a route that discards the traffic.
        let mut snap = snapshot_with_paths(&[("10.0.0.0", 8, through(None, 3))]);
        let mut blackhole = r4("10.9.9.9", 32, 0);
        blackhole.kind = 6; // RTN_BLACKHOLE
        blackhole.next_hop = NextHopV4::Path(through(None, 0));
        snap.v4.insert(blackhole, Position::Back);
        assert_eq!(snap.resolve_v4("10.9.9.9".parse().unwrap()), None);
        assert_eq!(snap.resolve_v4("192.0.2.1".parse().unwrap()), None);
        assert_eq!(snap.resolve_v6("2001:db8::1".parse().unwrap()), None);
    }

    #[test]
    fn a_link_local_address_is_resolved_without_naming_an_interface() {
        let target: Ipv6Addr = "fe80::1".parse().unwrap();
        let empty = FibSnapshot::new();
        let mut covered = FibSnapshot::new();
        let mut route = r6("fe80::", 64, 256);
        route.next_hop = NextHopV6::Path(through(None, 3));
        covered.v6.insert(route, Position::Back);
        for (snap, matched_len, route) in [(empty, 0, None), (covered, 64, Some(in_main(256)))] {
            assert_eq!(
                snap.resolve_v6(target),
                Some(Resolution {
                    next_hop: ImmediateNextHop::direct(target.into()),
                    matched_len,
                    attached: true,
                    route,
                })
            );
        }
    }

    #[test]
    fn default_route_matches_everything() {
        let snap = snap_with_v4(&[("0.0.0.0", 0, 200)]);
        assert!(snap.is_v4_reachable("1.2.3.4".parse().unwrap()));
        assert!(snap.is_v4_reachable("255.255.255.255".parse().unwrap()));
    }

    #[test]
    fn longest_prefix_wins() {
        // /8 with metric 100, /24 with metric 50 — /24 is more specific
        let snap = snap_with_v4(&[("10.0.0.0", 8, 100), ("10.20.30.0", 24, 50)]);
        // Address in the /24 subnet → metric 50 (the more-specific route)
        assert_eq!(snap.igp_metric_v4("10.20.30.5".parse().unwrap()), Some(50));
        // Address in /8 but outside /24 → metric 100
        assert_eq!(snap.igp_metric_v4("10.99.0.1".parse().unwrap()), Some(100));
    }

    #[test]
    fn same_prefix_lowest_priority_wins_whatever_the_load_order() {
        // Issue #56. fib_table_lookup walks a leaf's aliases in ascending
        // priority and uses the first, so metric 10 must win over 100 no
        // matter which order the routes were dumped or added in.
        for entries in [
            [("198.51.100.0", 24, 10), ("198.51.100.0", 24, 100)],
            [("198.51.100.0", 24, 100), ("198.51.100.0", 24, 10)],
        ] {
            let snap = snap_with_v4(&entries);
            assert_eq!(snap.routes_v4().count(), 2, "both routes are kept");
            assert_eq!(
                snap.igp_metric_v4("198.51.100.7".parse().unwrap()),
                Some(10)
            );
            let route = snap.route_to_v4("198.51.100.7".parse().unwrap()).unwrap();
            assert_eq!(route.slot.dst.to_string(), "198.51.100.0/24");
        }
        for entries in [
            [("2001:db8:1::", 64, 10), ("2001:db8:1::", 64, 100)],
            [("2001:db8:1::", 64, 100), ("2001:db8:1::", 64, 10)],
        ] {
            let snap = snap_with_v6(&entries);
            assert_eq!(snap.routes_v6().count(), 2);
            assert_eq!(
                snap.igp_metric_v6("2001:db8:1::7".parse().unwrap()),
                Some(10)
            );
            assert!(snap.route_to_v6("2001:db8:2::1".parse().unwrap()).is_none());
        }
    }

    #[test]
    fn no_match_returns_none_metric() {
        let snap = snap_with_v4(&[("192.168.0.0", 16, 10)]);
        assert_eq!(snap.igp_metric_v4("10.0.0.1".parse().unwrap()), None);
    }

    #[test]
    fn ipv6_subnet_matches() {
        let snap = snap_with_v6(&[("2001:db8::", 32, 5)]);
        assert!(snap.is_v6_reachable("2001:db8::1".parse().unwrap()));
        assert!(!snap.is_v6_reachable("2001:db9::1".parse().unwrap()));
    }

    #[test]
    fn ipv6_default_route_matches_everything() {
        let snap = snap_with_v6(&[("::", 0, 1)]);
        assert!(snap.is_v6_reachable("::1".parse().unwrap()));
        assert!(snap.is_v6_reachable("2001:db8::1".parse().unwrap()));
    }

    // ── FibSnapshot IPv6 reachability ─────────────────────────────────────────

    #[test]
    fn ipv6_link_local_without_a_route_is_reachable() {
        // fe80::/10 addresses are on-link — reachable even with an empty snapshot.
        let snap = FibSnapshot::new();
        assert!(snap.is_v6_reachable("fe80::1".parse().unwrap()));
        assert!(snap.is_v6_reachable("fe80::dead:beef".parse().unwrap()));
        // febf:: is still in fe80::/10 (second byte & 0xc0 == 0x80)
        assert!(snap.is_v6_reachable("febf::1".parse().unwrap()));
        // fec0:: is NOT link-local (second byte 0xc0 & 0xc0 == 0xc0 ≠ 0x80)
        assert!(!snap.is_v6_reachable("fec0::1".parse().unwrap()));
    }

    #[test]
    fn ipv6_non_link_local_needs_route() {
        let snap = FibSnapshot::new();
        // 2001:db8:: is not link-local; needs a route.
        assert!(!snap.is_v6_reachable("2001:db8::1".parse().unwrap()));
        let snap = snap_with_v6(&[("2001:db8::", 32, 10)]);
        assert!(snap.is_v6_reachable("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn igp_metric_v6_returns_metric_of_covering_route() {
        let snap = snap_with_v6(&[("2001:db8::", 32, 100), ("2001:db8:1::", 48, 20)]);
        // /48 is more specific → metric 20
        assert_eq!(
            snap.igp_metric_v6("2001:db8:1::1".parse().unwrap()),
            Some(20)
        );
        // In /32 but outside /48 → metric 100
        assert_eq!(
            snap.igp_metric_v6("2001:db8:2::1".parse().unwrap()),
            Some(100)
        );
        // Completely uncovered
        assert_eq!(snap.igp_metric_v6("2001:db9::1".parse().unwrap()), None);
    }

    // ── Negative routes (issue #57) ──────────────────────────────────────────
    //
    // ip-route(8): blackhole, unreachable and prohibit destinations "are
    // unreachable"; a selected throw route ends the lookup in the table
    // "pretending that no route was found". fib_table_lookup returns the
    // selected alias's fib_props error without backtracking, and
    // fib6_table_lookup backtracks only when the node yields no route, so a
    // negative route hides every shorter route that also covers the address.

    const NEGATIVE_KINDS: [RouteKind; 4] = [
        RouteKind::Reject(RejectKind::Blackhole),
        RouteKind::Reject(RejectKind::Unreachable),
        RouteKind::Reject(RejectKind::Prohibit),
        RouteKind::Throw,
    ];

    fn neg4(network: &str, prefix_len: u8, metric: u32, kind: RouteKind) -> KernelRouteV4 {
        KernelRouteV4 {
            kind: kind.rtm_type(),
            ..r4(network, prefix_len, metric)
        }
    }

    /// A negative IPv6 route as the kernel reports it: on the loopback device
    /// (ifindex 1), which also keeps it distinct from [`r6`]'s device-less
    /// unicast route under `rt6_duplicate_nexthop`.
    fn neg6(network: &str, prefix_len: u8, metric: u32, kind: RouteKind) -> KernelRouteV6 {
        KernelRouteV6 {
            kind: kind.rtm_type(),
            next_hop: NextHopV6::Path(NextHopPath {
                gateway: None,
                oif: std::num::NonZeroU32::new(1),
                onlink: false,
            }),
            ..r6(network, prefix_len, metric)
        }
    }

    /// The lookup outcome must name the negative route and its kind.
    fn assert_negative<R: std::fmt::Debug + PartialEq>(
        got: FibLookup<'_, R>,
        route: &R,
        kind: RouteKind,
    ) {
        match (got, kind) {
            (FibLookup::Reject { route: r, kind: k }, RouteKind::Reject(want)) => {
                assert_eq!(r, route);
                assert_eq!(k, want);
            }
            (FibLookup::Throw(r), RouteKind::Throw) => assert_eq!(r, route),
            (other, _) => panic!("expected {kind:?} via {route:?}, got {other:?}"),
        }
    }

    #[test]
    fn ipv4_negative_route_beneath_a_covering_route_is_unreachable_until_removed() {
        let covered: Ipv4Addr = "10.1.2.3".parse().unwrap();
        let elsewhere: Ipv4Addr = "10.2.0.1".parse().unwrap();
        for kind in NEGATIVE_KINDS {
            let neg = neg4("10.1.0.0", 16, 1024, kind);
            let mut snap = snap_with_v4(&[("0.0.0.0", 0, 0)]);
            assert!(snap.v4.insert(neg.clone(), Position::Back));

            assert!(
                !snap.is_v4_reachable(covered),
                "{kind:?} must not fall through"
            );
            assert_eq!(snap.igp_metric_v4(covered), None, "{kind:?}");
            assert_eq!(snap.route_to_v4(covered), None, "{kind:?}");
            assert_negative(snap.lookup_v4(covered), &neg, kind);
            // Outside the negative prefix the default route still forwards.
            assert_eq!(snap.igp_metric_v4(elsewhere), Some(0), "{kind:?}");

            assert!(snap.v4.remove(&neg));
            assert!(snap.is_v4_reachable(covered), "{kind:?} removed");
            assert_eq!(snap.igp_metric_v4(covered), Some(0));
        }
    }

    #[test]
    fn ipv6_negative_route_beneath_a_covering_route_is_unreachable_until_removed() {
        let covered: Ipv6Addr = "2001:db8:1::3".parse().unwrap();
        let elsewhere: Ipv6Addr = "2001:db8:2::1".parse().unwrap();
        for kind in NEGATIVE_KINDS {
            let neg = neg6("2001:db8:1::", 48, 1024, kind);
            let mut snap = snap_with_v6(&[("::", 0, 1)]);
            assert!(snap.v6.insert(neg.clone(), Position::Back));

            assert!(
                !snap.is_v6_reachable(covered),
                "{kind:?} must not fall through"
            );
            assert_eq!(snap.igp_metric_v6(covered), None, "{kind:?}");
            assert_eq!(snap.route_to_v6(covered), None, "{kind:?}");
            assert_negative(snap.lookup_v6(covered), &neg, kind);
            assert_eq!(snap.igp_metric_v6(elsewhere), Some(1), "{kind:?}");

            assert!(snap.v6.remove(&neg));
            assert!(snap.is_v6_reachable(covered), "{kind:?} removed");
            assert_eq!(snap.igp_metric_v6(covered), Some(1));
        }
    }

    #[test]
    fn negative_and_unicast_routes_for_one_prefix_compete_on_priority() {
        // fib_table_lookup walks a leaf's aliases in ascending priority and
        // stops at the first one, whatever its type; IPv6 nodes are sorted by
        // metric the same way.
        let addr4: Ipv4Addr = "198.51.100.7".parse().unwrap();
        let addr6: Ipv6Addr = "2001:db8:1::7".parse().unwrap();
        for kind in NEGATIVE_KINDS {
            let mut snap = snap_with_v4(&[("198.51.100.0", 24, 100)]);
            snap.v4
                .insert(neg4("198.51.100.0", 24, 10, kind), Position::Back);
            snap.v6.insert(r6("2001:db8:1::", 64, 100), Position::Back);
            snap.v6
                .insert(neg6("2001:db8:1::", 64, 10, kind), Position::Back);
            assert!(!snap.is_v4_reachable(addr4), "{kind:?} at metric 10 wins");
            assert!(!snap.is_v6_reachable(addr6), "{kind:?} at metric 10 wins");

            let mut snap = snap_with_v4(&[("198.51.100.0", 24, 10)]);
            snap.v4
                .insert(neg4("198.51.100.0", 24, 100, kind), Position::Back);
            snap.v6.insert(r6("2001:db8:1::", 64, 10), Position::Back);
            snap.v6
                .insert(neg6("2001:db8:1::", 64, 100, kind), Position::Back);
            assert_eq!(snap.igp_metric_v4(addr4), Some(10), "{kind:?} at 100 loses");
            assert_eq!(snap.igp_metric_v6(addr6), Some(10), "{kind:?} at 100 loses");
        }
    }

    #[test]
    fn a_longer_unicast_route_inside_a_negative_prefix_still_forwards() {
        // Longest prefix first: the negative route only decides for addresses
        // where it is the longest match.
        for kind in NEGATIVE_KINDS {
            let mut snap = snap_with_v4(&[("10.1.0.0", 16, 50)]);
            snap.v4.insert(neg4("10.0.0.0", 8, 0, kind), Position::Back);
            assert_eq!(snap.igp_metric_v4("10.1.9.9".parse().unwrap()), Some(50));
            assert!(!snap.is_v4_reachable("10.2.9.9".parse().unwrap()));

            let mut snap = snap_with_v6(&[("2001:db8:1::", 48, 50)]);
            snap.v6
                .insert(neg6("2001:db8::", 32, 0, kind), Position::Back);
            assert_eq!(
                snap.igp_metric_v6("2001:db8:1::9".parse().unwrap()),
                Some(50)
            );
            assert!(!snap.is_v6_reachable("2001:db8:2::9".parse().unwrap()));
        }
    }

    #[test]
    fn ipv6_negative_route_over_link_local_space_is_honoured() {
        // The link-local fallback is for "no route", not for a route that
        // rejects: RTM_GETROUTE for an address beneath a prohibit route
        // answers EACCES (checked against the kernel in kernel_fib_netns.rs).
        let covered: Ipv6Addr = "fe80:1234::1".parse().unwrap();
        let other: Ipv6Addr = "fe80::1".parse().unwrap();
        for kind in NEGATIVE_KINDS {
            let neg = neg6("fe80:1234::", 64, 100, kind);
            let mut snap = FibSnapshot::new();
            snap.v6.insert(neg.clone(), Position::Back);
            assert!(!snap.is_v6_reachable(covered), "{kind:?}");
            assert_negative(snap.lookup_v6(covered), &neg, kind);
            assert!(
                snap.is_v6_reachable(other),
                "{kind:?}: uncovered link-local"
            );

            let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
            let oracle = fib.oracle();
            fib.shared
                .snapshot
                .write()
                .unwrap()
                .v6
                .insert(neg.clone(), Position::Back);
            assert!(
                !oracle.is_v6_reachable(covered),
                "{kind:?} via KernelOracle"
            );
            assert!(oracle.is_v6_reachable(other));
            fib.shared.snapshot.write().unwrap().v6.remove(&neg);
            assert!(
                oracle.is_v6_reachable(covered),
                "{kind:?} removed: fallback again"
            );
        }
    }

    #[test]
    fn ipv6_route_preference_ranks_routes_of_one_metric() {
        // rt6_score_route adds IPV6_DECODE_PREF(pref) << 2 ("1:low,2:med,
        // 3:high") and find_match keeps only a strictly better score, so a
        // higher preference beats list order within the lowest-metric group,
        // whatever the route types.
        let addr: Ipv6Addr = "2001:db8:1::7".parse().unwrap();
        let blackhole = RouteKind::Reject(RejectKind::Blackhole);
        let with_pref = |mut r: KernelRouteV6, preference| {
            r.preference = preference;
            r
        };
        // Negative routes are always medium: ip6_route_info_create overwrites
        // their fib6_flags, dropping RTF_PREF.
        let cases = [
            // (first, second, reachable)
            (
                neg6("2001:db8:1::", 64, 100, blackhole),
                with_pref(r6("2001:db8:1::", 64, 100), RoutePreference::High),
                true,
            ),
            (
                with_pref(r6("2001:db8:1::", 64, 100), RoutePreference::Low),
                neg6("2001:db8:1::", 64, 100, blackhole),
                false,
            ),
            // Equal preference: list order (the earlier route).
            (
                neg6("2001:db8:1::", 64, 100, blackhole),
                r6("2001:db8:1::", 64, 100),
                false,
            ),
            (
                r6("2001:db8:1::", 64, 100),
                neg6("2001:db8:1::", 64, 100, blackhole),
                true,
            ),
            // A lower metric beats any preference: preference only ranks
            // routes within one metric group.
            (
                neg6("2001:db8:1::", 64, 10, blackhole),
                with_pref(r6("2001:db8:1::", 64, 100), RoutePreference::High),
                false,
            ),
        ];
        for (first, second, reachable) in cases {
            let mut snap = FibSnapshot::new();
            snap.v6.insert(first.clone(), Position::Back);
            snap.v6.insert(second.clone(), Position::Back);
            assert_eq!(
                snap.is_v6_reachable(addr),
                reachable,
                "{first:?} then {second:?}"
            );
        }
    }

    #[test]
    fn kernel_oracle_reports_a_negative_route_as_unreachable() {
        let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
        let oracle = fib.oracle();
        {
            let mut snap = fib.shared.snapshot.write().unwrap();
            snap.v4.insert(r4("0.0.0.0", 0, 0), Position::Back);
            snap.v4.insert(
                neg4("192.0.2.0", 24, 0, RouteKind::Reject(RejectKind::Blackhole)),
                Position::Back,
            );
            snap.v6.insert(r6("::", 0, 1), Position::Back);
            snap.v6.insert(
                neg6("2001:db8::", 32, 1, RouteKind::Reject(RejectKind::Prohibit)),
                Position::Back,
            );
        }
        assert!(!oracle.is_v4_reachable("192.0.2.1".parse().unwrap()));
        assert_eq!(oracle.igp_metric_v4("192.0.2.1".parse().unwrap()), None);
        assert!(oracle.is_v4_reachable("198.51.100.1".parse().unwrap()));
        assert!(!oracle.is_v6_reachable("2001:db8::1".parse().unwrap()));
        assert_eq!(oracle.igp_metric_v6("2001:db8::1".parse().unwrap()), None);
        assert!(oracle.is_v6_reachable("2001:db9::1".parse().unwrap()));
    }

    // ── KernelOracle ─────────────────────────────────────────────────────────

    #[test]
    fn kernel_oracle_v4_reachability_and_metric() {
        let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
        let oracle = fib.oracle();

        assert!(!oracle.is_v4_reachable("10.0.0.1".parse().unwrap()));
        assert_eq!(oracle.igp_metric_v4("10.0.0.1".parse().unwrap()), None);

        fib.shared
            .snapshot
            .write()
            .unwrap()
            .v4
            .insert(r4("10.0.0.0", 8, 42), Position::Back);

        assert!(oracle.is_v4_reachable("10.1.2.3".parse().unwrap()));
        assert_eq!(oracle.igp_metric_v4("10.1.2.3".parse().unwrap()), Some(42));
        assert_eq!(oracle.igp_metric_v4("11.0.0.1".parse().unwrap()), None);
    }

    #[test]
    fn kernel_oracle_v6_reachability_and_metric() {
        let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
        let oracle = fib.oracle();

        // Link-local is always reachable even without a route.
        assert!(oracle.is_v6_reachable("fe80::1".parse().unwrap()));
        assert!(!oracle.is_v6_reachable("2001:db8::1".parse().unwrap()));
        assert_eq!(oracle.igp_metric_v6("2001:db8::1".parse().unwrap()), None);

        fib.shared
            .snapshot
            .write()
            .unwrap()
            .v6
            .insert(r6("2001:db8::", 32, 7), Position::Back);

        assert!(oracle.is_v6_reachable("2001:db8::1".parse().unwrap()));
        assert_eq!(
            oracle.igp_metric_v6("2001:db8::1".parse().unwrap()),
            Some(7)
        );
        assert_eq!(oracle.igp_metric_v6("2001:db9::1".parse().unwrap()), None);
    }

    // ── KernelFib construction and spawn ─────────────────────────────────────

    #[test]
    fn kernel_fib_new_snapshot_is_empty() {
        let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
        let snap = fib.snapshot().read().unwrap().clone();
        assert!(snap.v4.is_empty());
        assert!(snap.v6.is_empty());
    }

    #[tokio::test]
    async fn spawn_succeeds_on_non_linux() {
        // On non-Linux (macOS) spawn() is a no-op that returns Ok(()) immediately.
        // On Linux this would block indefinitely; the cfg guard prevents that.
        #[cfg(not(target_os = "linux"))]
        {
            let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
            fib.spawn().await.expect("spawn must succeed on non-Linux");
        }
    }

    #[test]
    fn kernel_oracle_queries_live_snapshot() {
        let (fib, _rx) = KernelFib::new(RT_TABLE_MAIN);
        let oracle = fib.oracle();

        // Empty → nothing reachable
        assert!(!oracle.is_v4_reachable("10.0.0.1".parse().unwrap()));

        // Inject a route directly
        {
            let mut snap = fib.shared.snapshot.write().unwrap();
            snap.v4.insert(r4("10.0.0.0", 8, 10), Position::Back);
        }

        // Oracle now sees the injected route
        assert!(oracle.is_v4_reachable("10.1.2.3".parse().unwrap()));
        assert_eq!(oracle.igp_metric_v4("10.1.2.3".parse().unwrap()), Some(10));
    }

    #[test]
    fn change_receiver_fires_when_snapshot_written() {
        let (fib, rx) = KernelFib::new(RT_TABLE_MAIN);
        // Initially unchanged.
        assert!(!rx.has_changed().unwrap());

        // Simulate what the event loop does: write to snapshot and send.
        fib.shared
            .snapshot
            .write()
            .unwrap()
            .v4
            .insert(r4("192.168.1.0", 24, 20), Position::Back);
        let _ = fib.shared.change_tx.send(());

        assert!(rx.has_changed().unwrap());
    }
}
