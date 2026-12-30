//! FIB integration for ironbgpd.
//!
//! Two components:
//!
//! - [`DaemonOracle`] — wraps [`ironbgp_sys::KernelOracle`] and implements
//!   [`NextHopOracle`] so the BGP decision process (RFC 4271 §9.1 steps 1 & 8)
//!   can consult the live kernel FIB for next-hop reachability and IGP metrics.
//!
//! - [`FibManager`] — consumes [`BestPathChange`] values from the event loop
//!   and forwards them to a background task that issues `RTM_NEWROUTE` /
//!   `RTM_DELROUTE` netlink calls.
//!
//! - [`log_fib_status`] — logs the kernel FIB snapshot's health transitions
//!   (`ironbgp-sys` has no logging of its own). While the snapshot is
//!   degraded the oracle keeps answering from it; see
//!   [`ironbgp_sys::SnapshotHealth`].
//!
//! # Immediate next hop
//!
//! `NEXT_HOP` may be several hops away. RFC 4271 §5.1.3: "The immediate
//! next-hop address is determined by performing a recursive route lookup
//! operation for the IP address in the `NEXT_HOP` attribute". The writer task
//! does that lookup ([`ResolveImmediate`]) as it writes each route, and again
//! for every route it holds when the resolving table changes
//! ([`ApplyFibChange::on_routing_change`]; §9.1.2 requires it of a changed
//! immediate next hop).
//!
//! A route that cannot be installed — `NEXT_HOP` does not resolve, or the
//! kernel refuses the route — leaves no BGP route of this daemon's for its
//! prefix. It stays in the Loc-RIB and stays advertised: selection has no
//! feedback from the writer. The count is
//! `ironbgpd_bgp_fib_routes_uninstalled`, each one is logged, and it is tried
//! again on the next change of the resolving table.
//!
//! # This host as the next hop
//!
//! RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as the
//! next hop." A route whose `NEXT_HOP` is one of this host's addresses, or
//! resolves through a gateway that is, is not installed, in either family
//! ([`ironbgp_sys::KernelOracle::next_hop_v4`]). Addresses added and removed at
//! run time are followed like any change of the resolving table. Selection
//! treats such a next hop as resolvable, because a route originated here
//! normally has it and is advertised with it; a *received* route with it is
//! ruled out before selection (`daemon::own_addresses`).
//!
//! # Another source's route
//!
//! The writer never replaces or deletes a route it did not add
//! ([`ironbgp_sys::FibWriter`]). RFC 4271 §3.2 makes it a local policy
//! "whether a BGP route should override a route to the same destination
//! installed by another source", and the policy is that it does not. A route
//! another one stands in the way of, at the same prefix, table and metric, is
//! *blocked*: counted in `ironbgpd_bgp_fib_routes_blocked` and among the
//! uninstalled, and tried again on a timer, since the other route going away
//! need not be seen. It stays selected and advertised: the destination is then
//! forwarded by that other route.
//!
//! [`adopt_record`] keeps what is this daemon's across restarts ([`journal`]).
//!
//! # When changes cannot be recorded
//!
//! No kernel route is changed unless the change of ownership is on record
//! first. When the journal fails, the writer task stops writing: the kernel
//! keeps what it has, what is wanted stays pending (one entry per prefix, the
//! latest), readiness reports `kernel_fib_journal_unwritable`, and
//! `ironbgpd_bgp_fib_journal_failing` is 1. It tries to rewrite the journal
//! on a backoff and, once that succeeds, applies what is pending and resolves
//! every route again. Nothing but repairing the storage is needed.
//!
//! # A removal that fails
//!
//! A route of its own the writer could not delete stays its own
//! ([`FibWrite::unfinished`]). The writer task tries again on the same timer as
//! a blocked route, whether or not the prefix is ever announced or withdrawn
//! again.
//!
//! # Deduplication
//!
//! Rather than a bounded channel (which silently drops updates when full),
//! `FibManager` maintains a `HashMap<Nlri, PendingOp>` for each address
//! family, protected by a `std::sync::Mutex`. Every `apply_v4/v6` call
//! overwrites the entry for that NLRI — only the *latest desired state* per
//! prefix is kept. A [`tokio::sync::Notify`] signals the background writer
//! that work is pending.
//!
//! This eliminates silent drops during full-table convergence and naturally
//! coalesces rapid best-path oscillations (e.g., from FIB re-evaluation) into
//! a single kernel operation per prefix.
//!
//! Keeping only the latest operation is sound because every operation sets the
//! prefix's state — unicast route, null route or nothing — whatever the kernel
//! holds (the [`FibWrite`] contract). A superseded operation therefore leaves
//! nothing behind for the latest one to miss. It did not hold while a
//! withdrawal named the route type to delete (issue #266).

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt,
    future::Future,
    hash::Hash,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ironbgp_rib::{
    BestPathChange,
    oracle::{NextHopOracle, ResolutionToken},
};
use ironbgp_sys::{
    FibStatus, FibWrite, Forwarding, KernelOracle as SysOracle, RouteLedger, SnapshotHealth,
    fib::{Change, DegradedCause, ImmediateNextHop, NoNextHop, Resolution, is_unrecorded},
};
use ironbgp_types::{IpAddress, NextHop, Nlri};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    shutdown::{ShutdownMode, coordinator::KernelOutcome},
    supervision::fib::{FibFailures, ObservedFibWriter},
};

mod failure_log;
pub(crate) mod journal;

use failure_log::{Failed, Failure, FailureLog};

/// The first wait before a blocked route is tried again, and the longest.
const BLOCKED_RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// How often an idle writer checks that its record can still be written.
const RECORD_CHECK: Duration = Duration::from_secs(5);

/// The first wait before trying to rewrite a failed journal, and the longest.
const RECOVERY_BACKOFF: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// Gives `writer` the record of its own routes kept at `path`, removes those a
/// previous run left behind, and reports the BGP routes it does not know.
///
/// # Errors
///
/// If the journal cannot be used, with what to do about it. The writer must not
/// then be written with.
pub(crate) async fn adopt_record(
    writer: ironbgp_sys::FibWriter,
    path: Option<&std::path::Path>,
) -> Result<(ironbgp_sys::FibWriter, Arc<journal::FibJournal>), String> {
    let unusable = |why: &str| {
        let path = path.map_or_else(|| "(none)".to_owned(), |p| p.display().to_string());
        format!(
            "cannot use the kernel route journal {path}: {why}. No route is installed \
             that cannot be recorded. Make its directory writable, set [daemon] \
             fib_journal to a writable path (a tmpfs is enough), or set [daemon] \
             fib_install = false to run without installing routes"
        )
    };
    let path_given = path.ok_or_else(|| unusable("no path is configured"))?;
    let (journal, left_behind) = journal::FibJournal::open(path_given, &journal::kernel_scope())
        .map_err(|e| unusable(&e.to_string()))?;
    let journal = Arc::new(journal);
    let writer = writer.with_ledger(Arc::clone(&journal) as Arc<dyn RouteLedger>);
    let mut removed = 0usize;
    let mut failures = FailureLog::default();
    for route in &left_behind {
        match writer.remove_left_behind(route).await {
            Ok(there) => removed += usize::from(there),
            Err(e) if is_unrecorded(&e) => return Err(unusable(&e.to_string())),
            Err(e) => failures.report(
                afi_of(route.destination),
                &Failed {
                    failure: Failure::LeftBehind,
                    prefix: &format_args!("{}/{}", route.destination, route.prefix_len),
                    next_hop: None,
                    gateway: None,
                    error: Some(&e),
                },
            ),
        }
    }
    failures.log_rest();
    if removed > 0 {
        tracing::info!(removed, "removed the routes a previous run left behind");
    }
    if let Some(why) = journal.failure() {
        return Err(unusable(&why));
    }
    tracing::info!(path = %journal.path().display(), "kernel route journal open");
    match writer.bgp_routes().await {
        Ok((v4, v6)) if !v4.is_empty() || !v6.is_empty() => tracing::warn!(
            v4 = v4.len(),
            v6 = v6.len(),
            "the table holds BGP routes this daemon has no record of adding; they are left \
             alone, and a route for one of their prefixes at fib_metric is not installed"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!("failed to list BGP routes: {e}"),
    }
    Ok((writer, journal))
}

/// The metrics' `afi`.
fn afi_of(address: IpAddr) -> &'static str {
    match address {
        IpAddr::V4(_) => Ipv4Addr::AFI,
        IpAddr::V6(_) => Ipv6Addr::AFI,
    }
}

// ── DaemonOracle ─────────────────────────────────────────────────────────────

/// Implements [`NextHopOracle`] by querying the in-process [`FibSnapshot`].
///
/// [`FibSnapshot`]: ironbgp_sys::FibSnapshot
// Constructed only on Linux (where KernelFib::spawn() populates the snapshot);
// tests on all platforms use it directly.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct DaemonOracle(
    pub(crate) SysOracle,
    /// `None` where routes are not installed, so none can capture its next hop.
    pub(crate) Option<InstallSlot>,
);

/// Where the writer puts routes, `fib_table` and `fib_metric`, beside the
/// table next hops are resolved in, `next_hop_table`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InstallSlot {
    pub(crate) table: u32,
    pub(crate) metric: u32,
    /// 0 resolves against every table.
    pub(crate) resolving_table: u32,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // as DaemonOracle
impl InstallSlot {
    /// The table a write ends up in: Linux puts table 0 in `main`.
    fn written_table(self) -> u32 {
        if self.table == 0 { 254 } else { self.table }
    }

    /// Whether a route written here is one next hops are resolved with.
    fn changes_resolution(self) -> bool {
        self.resolving_table == 0 || self.resolving_table == self.written_table()
    }

    /// The metric a route gets: Linux gives an IPv6 route of metric 0 the
    /// metric 1024.
    fn written_metric(self, destination: IpAddr) -> u32 {
        if self.metric == 0 && destination.is_ipv6() {
            1024
        } else {
            self.metric
        }
    }
}

impl NextHopOracle for DaemonOracle {
    fn is_reachable(&self, next_hop: &NextHop) -> bool {
        match next_hop {
            NextHop::V4(addr) => self.0.is_v4_reachable(*addr),
            NextHop::V6(addr) => self.0.is_v6_reachable(*addr),
            NextHop::V6WithLinkLocal { global, link_local } => {
                // RFC 4760 §3: the link-local is included so the receiver can
                // forward even when the global address isn't reachable via the
                // main routing table (e.g. speaker has no global IPv6, or the
                // global is a loopback like ::1 that only exists in table local).
                // Prefer the global when it's reachable; fall back to link-local.
                if !global.is_unspecified() && self.0.is_v6_reachable(*global) {
                    true
                } else {
                    self.0.is_v6_reachable(*link_local)
                }
            }
        }
    }

    /// RFC 4271 §9.1.2 / §9.1.2.1: not resolvable if a route for the prefix,
    /// installed into the resolving table, would itself become the longest
    /// match for `NEXT_HOP`, unless an attached subnet resolves it, in which
    /// case no route is used to forward to it.
    fn is_resolvable_for(&self, next_hop: &NextHop, destination: IpAddr, prefix_len: u8) -> bool {
        if !self.is_reachable(next_hop) {
            return false;
        }
        let resolved = match next_hop {
            NextHop::V4(addr) => self.0.resolve_v4(*addr).map(|r| (IpAddr::V4(*addr), r)),
            NextHop::V6(addr) => self.0.resolve_v6(*addr).map(|r| (IpAddr::V6(*addr), r)),
            NextHop::V6WithLinkLocal { global, link_local } => [*global, *link_local]
                .into_iter()
                .filter(|a| !a.is_unspecified())
                .find_map(|a| self.0.resolve_v6(a).map(|r| (IpAddr::V6(a), r))),
        };
        let Some((target, resolution)) = resolved else {
            // The table changed since `is_reachable`; the change is signalled.
            return false;
        };
        let recursive = self
            .1
            .is_some_and(|slot| captures(slot, &resolution, destination, prefix_len, target));
        if recursive {
            log_recursive_next_hop(destination, prefix_len, target);
        }
        !recursive
    }

    /// The kernel snapshot's: raised under its write lock by every change to
    /// the routes lookups use, each of which is then signalled to the event
    /// loop, which calls `on_fib_change`.
    fn generation(&self) -> Option<u64> {
        Some(self.0.generation())
    }

    /// What every answer above is computed from: the reachability and metric
    /// lookups, and the resolution (resolving route's length, table and
    /// metric, whether it is attached, and the immediate next hop) of each
    /// address `next_hop` carries. The install slot, the other input of
    /// [`is_resolvable_for`](Self::is_resolvable_for), is fixed at start-up.
    fn resolution_token(&self, next_hop: &NextHop) -> Option<ResolutionToken> {
        let resolutions = match next_hop {
            NextHop::V4(addr) => [self.0.resolve_v4(*addr), None],
            NextHop::V6(addr) => [self.0.resolve_v6(*addr), None],
            NextHop::V6WithLinkLocal { global, link_local } => [
                (!global.is_unspecified())
                    .then(|| self.0.resolve_v6(*global))
                    .flatten(),
                (!link_local.is_unspecified())
                    .then(|| self.0.resolve_v6(*link_local))
                    .flatten(),
            ],
        };
        Some(ResolutionToken::new((
            self.is_reachable(next_hop),
            self.igp_metric(next_hop),
            resolutions,
        )))
    }

    fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
        match next_hop {
            NextHop::V4(addr) => self.0.igp_metric_v4(*addr),
            NextHop::V6(addr) => self.0.igp_metric_v6(*addr),
            NextHop::V6WithLinkLocal { global, link_local } => {
                if !global.is_unspecified() && self.0.igp_metric_v6(*global).is_some() {
                    self.0.igp_metric_v6(*global)
                } else {
                    self.0.igp_metric_v6(*link_local)
                }
            }
        }
    }
}

/// Whether a route for `destination/prefix_len`, written into `slot`, would
/// become the route that resolves `next_hop`, or remove the one that does now
/// (RFC 4271 §9.1.2: unresolvable "if the route was installed in the routing
/// table"). That table is the one next hops are resolved in: a write into
/// another leaves resolution as it is, whatever the prefix.
///
/// - More specific than the resolving route: it would be followed instead, so
///   it would resolve itself (§9.1.2.1). Not for an attached subnet: the
///   immediate next hop is then `next_hop` on that interface, and no route is
///   followed to it.
/// - The same prefix in the same table with a lower metric: it would be
///   followed instead. Not for an attached subnet, as above.
/// - The same prefix, table and metric: excluded, attached or not. The first
///   reason, that the write would replace the resolving route, no longer
///   holds: the writer adds with exclusive creation, so the kernel would
///   refuse it and keep that route. Existing behaviour whose acceptance is
///   pending (`DECISIONS.md`, ADR-009).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // as DaemonOracle
fn captures(
    slot: InstallSlot,
    resolution: &Resolution,
    destination: IpAddr,
    prefix_len: u8,
    next_hop: IpAddr,
) -> bool {
    if !slot.changes_resolution() || !covers(destination, prefix_len, next_hop) {
        return false;
    }
    if prefix_len > resolution.matched_len {
        return !resolution.attached;
    }
    let Some(route) = resolution.route else {
        return false;
    };
    prefix_len == resolution.matched_len && route.table.get() == slot.written_table() && {
        let metric = slot.written_metric(destination);
        metric == route.priority || (metric < route.priority && !resolution.attached)
    }
}

/// Whether `destination/prefix_len` covers `addr`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // as DaemonOracle
fn covers(destination: IpAddr, prefix_len: u8, addr: IpAddr) -> bool {
    // The bits that differ, above the host part.
    let same_above = |a: u128, b: u128, width: u32| {
        (a ^ b)
            .checked_shr(width.saturating_sub(prefix_len.into()))
            .is_none_or(|above| above == 0)
    };
    match (destination, addr) {
        (IpAddr::V4(d), IpAddr::V4(a)) => same_above(u32::from(d).into(), u32::from(a).into(), 32),
        (IpAddr::V6(d), IpAddr::V6(a)) => same_above(d.into(), a.into(), 128),
        _ => false,
    }
}

/// §9.1.2.1: "Whenever a BGP speaker identifies a route that fails the
/// resolvability check because of mutual recursion, an error message SHOULD be
/// logged." Selection runs again on every change, so each prefix is named once.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // as DaemonOracle
fn log_recursive_next_hop(destination: IpAddr, prefix_len: u8, next_hop: IpAddr) {
    const MOST_NAMED: usize = 1024;
    static NAMED: Mutex<BTreeSet<(IpAddr, u8)>> = Mutex::new(BTreeSet::new());
    let Ok(mut named) = NAMED.lock() else { return };
    if named.len() < MOST_NAMED && named.insert((destination, prefix_len)) {
        tracing::warn!(
            prefix = %format!("{destination}/{prefix_len}"),
            %next_hop,
            "route not selected: installed, it would take over the resolution of its own next hop"
        );
    }
}

// ── FibManager ───────────────────────────────────────────────────────────────

/// An IPv6 `NEXT_HOP`: the address the kernel route is resolved from, and the
/// link-local address sent beside it (RFC 2545 §3), if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Ipv6NextHop {
    pub(crate) address: Ipv6Addr,
    pub(crate) link_local: Option<Ipv6Addr>,
}

impl From<Ipv6Addr> for Ipv6NextHop {
    fn from(address: Ipv6Addr) -> Self {
        Self {
            address,
            link_local: None,
        }
    }
}

impl fmt::Display for Ipv6NextHop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.address.fmt(f)
    }
}

/// The desired kernel state for an IPv4 prefix.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PendingV4 {
    /// A unicast route towards this `NEXT_HOP`.
    Install { next_hop: Ipv4Addr },
    /// RFC 7999: program a kernel null route (`RTN_BLACKHOLE`) for this prefix.
    Blackhole,
    /// Leave no BGP route for this prefix: a best path was withdrawn.
    Withdraw,
    /// Leave no BGP route for this prefix: a null route was released. The same
    /// kernel state as [`Withdraw`](Self::Withdraw), counted separately in the
    /// metrics.
    WithdrawBlackhole,
}

/// The desired kernel state for an IPv6 prefix.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PendingV6 {
    Install {
        next_hop: Ipv6NextHop,
    },
    /// RFC 7999: program a kernel null route (`RTN_BLACKHOLE`) for this prefix.
    Blackhole,
    /// Leave no BGP route for this prefix: a best path was withdrawn.
    Withdraw,
    /// Leave no BGP route for this prefix: a null route was released.
    WithdrawBlackhole,
}

/// Abstraction over FIB change application, enabling kernel-free unit testing.
///
/// The production implementation is [`FibManager`].  Tests can inject a
/// `RecordingFib` (defined in the test module) that records calls without
/// touching the kernel — same pattern as [`ironbgp_rib::oracle::NextHopOracle`].
pub(crate) trait ApplyFibChange: Send + Sync {
    fn apply_v4(&self, change: BestPathChange<Ipv4Addr>);
    fn apply_v6(&self, change: BestPathChange<Ipv6Addr>);
    /// Program a kernel null route for an IPv4 BLACKHOLE prefix (RFC 7999).
    fn apply_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>);
    /// Remove the kernel null route for an IPv4 BLACKHOLE prefix.
    fn withdraw_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>);
    /// Program a kernel null route for an IPv6 BLACKHOLE prefix (RFC 7999).
    fn apply_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>);
    /// Remove the kernel null route for an IPv6 BLACKHOLE prefix.
    fn withdraw_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>);
    /// The table next hops are resolved against has changed: resolve every
    /// route's immediate next hop again.
    fn on_routing_change(&self) {}
}

// ── Resolving the immediate next hop ─────────────────────────────────────────

/// Resolves a `NEXT_HOP` for the writer (RFC 4271 §5.1.3).
pub(crate) trait ResolveImmediate: Send + Sync + 'static {
    /// `None` when `next_hop` does not resolve, or not to another host.
    fn resolve_v4(&self, next_hop: Ipv4Addr) -> Option<Resolution>;
    /// IPv6 counterpart of [`resolve_v4`](Self::resolve_v4).
    fn resolve_v6(&self, next_hop: Ipv6NextHop) -> Option<Resolution>;
    /// Whether `next_hop` leads to this host itself, which is then why it is
    /// not resolved.
    fn is_this_host(&self, next_hop: IpAddr) -> bool {
        let _ = next_hop;
        false
    }
    /// Where routes are written, if a write there can disturb resolution.
    fn install_slot(&self) -> Option<InstallSlot>;
}

/// `next_hop` taken as it stands, with no route consulted.
fn unrouted(next_hop: IpAddr) -> Resolution {
    Resolution {
        next_hop: ImmediateNextHop::direct(next_hop),
        matched_len: 0,
        attached: true,
        route: None,
    }
}

/// Hands `NEXT_HOP` to the writer as the gateway. For platforms without a
/// kernel table to resolve it against, where the writer does nothing.
pub(crate) struct NextHopAsGateway;

impl ResolveImmediate for NextHopAsGateway {
    fn resolve_v4(&self, next_hop: Ipv4Addr) -> Option<Resolution> {
        Some(unrouted(next_hop.into()))
    }

    fn resolve_v6(&self, next_hop: Ipv6NextHop) -> Option<Resolution> {
        Some(unrouted(next_hop.address.into()))
    }

    fn install_slot(&self) -> Option<InstallSlot> {
        None
    }
}

/// Resolves from the live kernel snapshot, for a writer of `slot`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct KernelResolver {
    pub(crate) oracle: SysOracle,
    pub(crate) slot: InstallSlot,
}

/// `None` where there is no kernel table to resolve against.
impl ResolveImmediate for Option<KernelResolver> {
    fn resolve_v4(&self, next_hop: Ipv4Addr) -> Option<Resolution> {
        match self {
            Some(kernel) => kernel.resolve_v4(next_hop),
            None => NextHopAsGateway.resolve_v4(next_hop),
        }
    }

    fn resolve_v6(&self, next_hop: Ipv6NextHop) -> Option<Resolution> {
        match self {
            Some(kernel) => kernel.resolve_v6(next_hop),
            None => NextHopAsGateway.resolve_v6(next_hop),
        }
    }

    fn is_this_host(&self, next_hop: IpAddr) -> bool {
        self.as_ref().is_some_and(|k| k.is_this_host(next_hop))
    }

    fn install_slot(&self) -> Option<InstallSlot> {
        self.as_ref().and_then(ResolveImmediate::install_slot)
    }
}

impl ResolveImmediate for KernelResolver {
    fn resolve_v4(&self, next_hop: Ipv4Addr) -> Option<Resolution> {
        self.oracle.next_hop_v4(next_hop).ok()
    }

    fn resolve_v6(&self, next_hop: Ipv6NextHop) -> Option<Resolution> {
        match self.oracle.next_hop_v6(next_hop.address) {
            Ok(resolution) => return Some(resolution),
            Err(NoNextHop::ThisHost) => return None,
            Err(NoNextHop::Unresolved) => {}
        }
        // Selected on the strength of the link-local address, whose interface
        // is not known here: leave the kernel to judge the global one.
        next_hop
            .link_local
            .filter(|link_local| self.oracle.resolve_v6(*link_local).is_some())
            .map(|_| unrouted(next_hop.address.into()))
    }

    fn is_this_host(&self, next_hop: IpAddr) -> bool {
        let resolved = match next_hop {
            IpAddr::V4(a) => self.oracle.next_hop_v4(a),
            IpAddr::V6(a) => self.oracle.next_hop_v6(a),
        };
        resolved == Err(NoNextHop::ThisHost)
    }

    fn install_slot(&self) -> Option<InstallSlot> {
        Some(self.slot)
    }
}

/// Serialises FIB mutations from the BGP event loop to a background writer task.
///
/// `apply_v4/v6` are non-blocking: they overwrite the pending entry for the
/// given NLRI and signal the writer via a [`Notify`]. The writer drains both
/// maps in one batch per wakeup and issues the actual netlink calls.
///
/// Because each NLRI has exactly one pending slot, rapid best-path oscillations
/// are automatically coalesced — the kernel always converges to the correct
/// final state without intermediate churn, and no updates are ever dropped.
pub(crate) struct FibManager {
    pending_v4: Arc<Mutex<HashMap<Nlri<Ipv4Addr>, PendingV4>>>,
    pending_v6: Arc<Mutex<HashMap<Nlri<Ipv6Addr>, PendingV6>>>,
    reresolve: Arc<AtomicBool>,
    notify: Arc<Notify>,
    /// Asks the writer task to finish for good ([`FibManager::finish`]).
    finish: mpsc::UnboundedSender<Finish>,
    /// The prefixes whose latest kernel write failed.
    failures: FibFailures,
}

/// A request to the writer task to end, with where to say what it did.
struct Finish {
    mode: ShutdownMode,
    done: oneshot::Sender<KernelOutcome>,
}

impl FibManager {
    /// [`spawn`](Self::spawn) without the writer task's handle.
    #[cfg(test)]
    pub(crate) fn new<W, R>(writer: W, resolver: R) -> Self
    where
        W: FibWrite + Send + Sync + 'static,
        R: ResolveImmediate,
    {
        Self::spawn(writer, resolver).0
    }

    /// Starts the writer task. It never ends by itself: if the returned handle
    /// completes, nothing applies later changes to the kernel.
    ///
    /// Every write goes through an [`ObservedFibWriter`], which notes the
    /// prefixes whose latest write failed ([`Self::failures`]).
    pub(crate) fn spawn<W, R>(writer: W, resolver: R) -> (Self, JoinHandle<()>)
    where
        W: FibWrite + Send + Sync + 'static,
        R: ResolveImmediate,
    {
        let failures = FibFailures::default();
        let writer = ObservedFibWriter {
            writer,
            failures: failures.clone(),
        };
        let pending_v4 = Arc::new(Mutex::new(HashMap::new()));
        let pending_v6 = Arc::new(Mutex::new(HashMap::new()));
        let reresolve = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let (finish, finish_rx) = mpsc::unbounded_channel();
        let task = spawn_writer(
            writer,
            resolver,
            Arc::clone(&pending_v4),
            Arc::clone(&pending_v6),
            Arc::clone(&reresolve),
            Arc::clone(&notify),
            finish_rx,
        );
        let manager = Self {
            pending_v4,
            pending_v6,
            reresolve,
            notify,
            finish,
            failures,
        };
        (manager, task)
    }

    /// The prefixes whose latest kernel write failed, as readiness reports
    /// them.
    pub(crate) fn failures(&self) -> FibFailures {
        self.failures.clone()
    }

    /// Ends the writer task for good, as `mode` says, once nothing else
    /// would change a route. The caller has stopped the changes first (the
    /// event loop is quiesced): the task takes what is pending as it is.
    ///
    /// - [`ShutdownMode::Retain`]: what is pending is applied, so that the
    ///   kernel holds what the Loc-RIB last chose, and every route stays.
    ///   A prefix for which that could not be done is counted as unapplied:
    ///   its latest write failed, or none could be made because the route
    ///   journal cannot be written. The journal is then left as it was, for
    ///   the next start to go by.
    /// - [`ShutdownMode::Withdraw`]: what is pending is dropped, and every
    ///   route the writer holds is removed, null routes included. One that
    ///   cannot be is counted, and stays named in the route journal for the
    ///   next start to remove.
    ///
    /// Afterwards nothing is written, whatever is applied.
    ///
    /// If the task is already gone, the routes it left are not known: it
    /// returns what it can say, nothing removed.
    pub(crate) async fn finish(&self, mode: ShutdownMode) -> KernelOutcome {
        let (done, outcome) = oneshot::channel();
        let gone = match mode {
            ShutdownMode::Retain => KernelOutcome::Retained {
                routes: 0,
                unapplied: 0,
            },
            ShutdownMode::Withdraw => KernelOutcome::Withdrawn {
                removed: 0,
                failed: 0,
            },
        };
        let outcome = if self.finish.send(Finish { mode, done }).is_err() {
            gone
        } else {
            outcome.await.unwrap_or(gone)
        };
        match outcome {
            KernelOutcome::Retained { routes, .. } => KernelOutcome::Retained {
                routes,
                unapplied: self.unapplied(),
            },
            withdrawn @ KernelOutcome::Withdrawn { .. } => withdrawn,
        }
    }

    /// The prefixes not as last asked: still pending, or written and failed.
    fn unapplied(&self) -> usize {
        let mut prefixes: HashSet<(IpAddr, u8)> = self.failures.prefixes().into_iter().collect();
        prefixes.extend(
            self.pending_v4
                .lock()
                .unwrap()
                .keys()
                .map(|n| (IpAddr::from(n.prefix().ip()), n.prefix_len())),
        );
        prefixes.extend(
            self.pending_v6
                .lock()
                .unwrap()
                .keys()
                .map(|n| (IpAddr::from(n.prefix().ip()), n.prefix_len())),
        );
        prefixes.len()
    }

    /// Snapshot the pending IPv4 map — used only in tests.
    #[cfg(test)]
    pub(crate) fn pending_v4_snapshot(&self) -> HashMap<Nlri<Ipv4Addr>, PendingV4> {
        self.pending_v4.lock().unwrap().clone()
    }

    /// Snapshot the pending IPv6 map — used only in tests.
    #[cfg(test)]
    pub(crate) fn pending_v6_snapshot(&self) -> HashMap<Nlri<Ipv6Addr>, PendingV6> {
        self.pending_v6.lock().unwrap().clone()
    }
}

impl ApplyFibChange for FibManager {
    /// Record the desired FIB state for the prefix in `change`.
    ///
    /// For `Announced`: records `Install { next_hop }`. For `Withdrawn`: records
    /// `Withdraw`. For `Unchanged`: no-op. A route with no usable IPv4 next hop
    /// cannot be installed, so it records `Withdraw` too: the kernel does not
    /// keep the route this daemon added for one no longer selected (ADR-109).
    ///
    /// If a pending entry already exists for this NLRI, it is overwritten —
    /// only the latest desired state is retained.
    fn apply_v4(&self, change: BestPathChange<Ipv4Addr>) {
        let (nlri, op) = match change {
            BestPathChange::Announced(nlri, route) => {
                let op = match route.next_hop {
                    Some(NextHop::V4(next_hop)) => PendingV4::Install { next_hop },
                    _ => PendingV4::Withdraw,
                };
                (nlri, op)
            }
            BestPathChange::Withdrawn(nlri) => (nlri, PendingV4::Withdraw),
            BestPathChange::Unchanged => return,
        };
        self.pending_v4.lock().unwrap().insert(nlri, op);
        self.notify.notify_one();
    }

    /// Record the desired FIB state for the IPv6 prefix in `change`.
    ///
    /// A route with no usable IPv6 next hop records `Withdraw`, as for IPv4.
    fn apply_v6(&self, change: BestPathChange<Ipv6Addr>) {
        let (nlri, op) = match change {
            BestPathChange::Announced(nlri, route) => {
                let next_hop = match route.next_hop {
                    Some(NextHop::V6(address)) => Some(Ipv6NextHop::from(address)),
                    Some(NextHop::V6WithLinkLocal { global, link_local }) => {
                        Some(if global.is_unspecified() {
                            Ipv6NextHop::from(link_local)
                        } else {
                            Ipv6NextHop {
                                address: global,
                                link_local: Some(link_local),
                            }
                        })
                    }
                    _ => None,
                };
                let op = next_hop.map_or(PendingV6::Withdraw, |next_hop| PendingV6::Install {
                    next_hop,
                });
                (nlri, op)
            }
            BestPathChange::Withdrawn(nlri) => (nlri, PendingV6::Withdraw),
            BestPathChange::Unchanged => return,
        };
        self.pending_v6.lock().unwrap().insert(nlri, op);
        self.notify.notify_one();
    }

    fn apply_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>) {
        self.pending_v4
            .lock()
            .unwrap()
            .insert(nlri, PendingV4::Blackhole);
        self.notify.notify_one();
    }

    fn withdraw_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>) {
        self.pending_v4
            .lock()
            .unwrap()
            .insert(nlri, PendingV4::WithdrawBlackhole);
        self.notify.notify_one();
    }

    fn apply_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>) {
        self.pending_v6
            .lock()
            .unwrap()
            .insert(nlri, PendingV6::Blackhole);
        self.notify.notify_one();
    }

    fn withdraw_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>) {
        self.pending_v6
            .lock()
            .unwrap()
            .insert(nlri, PendingV6::WithdrawBlackhole);
        self.notify.notify_one();
    }

    fn on_routing_change(&self) {
        self.reresolve.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

// ── Installed unicast routes ─────────────────────────────────────────────────

/// What happened to the last attempt to install a unicast route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Written {
    /// The kernel has the route, through this immediate next hop.
    Via(ImmediateNextHop),
    /// `NEXT_HOP` did not resolve, or is this host.
    Unresolved,
    /// The kernel refused the route.
    Refused,
    /// Another route holds the prefix at the writer's metric.
    Blocked,
}

#[derive(Debug, Clone, Copy)]
struct Unicast<N> {
    next_hop: N,
    written: Written,
}

/// The unicast routes of one family the writer has been asked for, with the
/// `NEXT_HOP` each is resolved from.
struct Unicasts<A: Family> {
    routes: HashMap<Nlri<A>, Unicast<A::NextHop>>,
    /// How many of them are not in the kernel.
    uninstalled: usize,
    /// How many of those another route stands in the way of.
    blocked: usize,
    /// Null routes (RFC 7999) another route stands in the way of.
    blocked_null: HashSet<Nlri<A>>,
    /// The failures, as logged so far.
    log: FailureLog,
}

impl<A: Family> Default for Unicasts<A> {
    fn default() -> Self {
        Self {
            routes: HashMap::new(),
            uninstalled: 0,
            blocked: 0,
            blocked_null: HashSet::new(),
            log: FailureLog::default(),
        }
    }
}

impl<A: Family> Unicasts<A> {
    fn written(&self, nlri: &Nlri<A>) -> Option<Written> {
        self.routes.get(nlri).map(|route| route.written)
    }

    fn insert(&mut self, nlri: Nlri<A>, route: Unicast<A::NextHop>) {
        let previous = self.routes.insert(nlri, route);
        self.count(previous, Some(route));
    }

    fn remove(&mut self, nlri: &Nlri<A>) {
        let previous = self.routes.remove(nlri);
        self.count(previous, None);
    }

    fn count(&mut self, before: Option<Unicast<A::NextHop>>, after: Option<Unicast<A::NextHop>>) {
        let missing = |route: Option<Unicast<A::NextHop>>| {
            usize::from(route.is_some_and(|r| !matches!(r.written, Written::Via(_))))
        };
        let blocked = |route: Option<Unicast<A::NextHop>>| {
            usize::from(route.is_some_and(|r| r.written == Written::Blocked))
        };
        self.uninstalled = self.uninstalled + missing(after) - missing(before);
        self.blocked = self.blocked + blocked(after) - blocked(before);
        self.publish();
    }

    /// Records whether the null route for `nlri` is blocked.
    fn set_null_blocked(&mut self, nlri: Nlri<A>, blocked: bool) {
        let changed = if blocked {
            self.blocked_null.insert(nlri)
        } else {
            self.blocked_null.remove(&nlri)
        };
        if changed {
            self.publish();
        }
    }

    fn publish(&self) {
        let null = self.blocked_null.len();
        crate::metrics::set_fib_routes_uninstalled(A::AFI, self.uninstalled + null);
        crate::metrics::set_fib_routes_blocked(A::AFI, self.blocked + null);
    }

    /// Counts and logs that `nlri` failed.
    fn failed(
        &mut self,
        nlri: Nlri<A>,
        failure: Failure,
        next_hop: Option<A::NextHop>,
        gateway: Option<IpAddr>,
        error: Option<&io::Error>,
    ) {
        self.log.report(
            A::AFI,
            &Failed {
                failure,
                prefix: &format_args!("{}/{}", nlri.prefix().ip(), nlri.prefix_len()),
                next_hop: next_hop.as_ref().map(|n| n as &dyn fmt::Display),
                gateway,
                error,
            },
        );
    }

    fn any_blocked(&self) -> bool {
        self.blocked > 0 || !self.blocked_null.is_empty()
    }
}

/// What the writer task remembers between batches.
#[derive(Default)]
pub(crate) struct RouteBook {
    v4: Unicasts<Ipv4Addr>,
    v6: Unicasts<Ipv6Addr>,
}

/// The parts of installing a unicast route that differ by address family.
trait Family: IpAddress + Hash + fmt::Display {
    type NextHop: Copy + Eq + Hash + fmt::Display + Send + Sync;
    const AFI: &'static str;

    fn resolve<R: ResolveImmediate>(resolver: &R, next_hop: Self::NextHop) -> Option<Resolution>;

    /// The address `next_hop` is resolved from.
    fn address(next_hop: Self::NextHop) -> IpAddr;

    /// A destination address of this family.
    fn address_of(destination: Self) -> IpAddr;

    fn install<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
        via: ImmediateNextHop,
    ) -> impl Future<Output = io::Result<()>> + Send;

    fn withdraw<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
    ) -> impl Future<Output = io::Result<()>> + Send;

    fn install_null<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
    ) -> impl Future<Output = io::Result<()>> + Send;
}

impl Family for Ipv4Addr {
    type NextHop = Ipv4Addr;
    const AFI: &'static str = "ipv4";

    fn resolve<R: ResolveImmediate>(resolver: &R, next_hop: Ipv4Addr) -> Option<Resolution> {
        resolver.resolve_v4(next_hop)
    }

    fn address(next_hop: Ipv4Addr) -> IpAddr {
        next_hop.into()
    }

    fn address_of(destination: Self) -> IpAddr {
        destination.into()
    }

    fn install<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
        via: ImmediateNextHop,
    ) -> impl Future<Output = io::Result<()>> + Send {
        writer.install_v4(nlri.prefix().ip(), nlri.prefix_len(), via)
    }

    fn withdraw<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        writer.withdraw_v4(nlri.prefix().ip(), nlri.prefix_len())
    }

    fn install_null<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        writer.install_blackhole_v4(nlri.prefix().ip(), nlri.prefix_len())
    }
}

impl Family for Ipv6Addr {
    type NextHop = Ipv6NextHop;
    const AFI: &'static str = "ipv6";

    fn resolve<R: ResolveImmediate>(resolver: &R, next_hop: Ipv6NextHop) -> Option<Resolution> {
        resolver.resolve_v6(next_hop)
    }

    fn address(next_hop: Ipv6NextHop) -> IpAddr {
        next_hop.address.into()
    }

    fn address_of(destination: Self) -> IpAddr {
        destination.into()
    }

    fn install<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
        via: ImmediateNextHop,
    ) -> impl Future<Output = io::Result<()>> + Send {
        writer.install_v6(nlri.prefix().ip(), nlri.prefix_len(), via)
    }

    fn withdraw<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        writer.withdraw_v6(nlri.prefix().ip(), nlri.prefix_len())
    }

    fn install_null<W: FibWrite + Sync>(
        writer: &W,
        nlri: Nlri<Self>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        writer.install_blackhole_v6(nlri.prefix().ip(), nlri.prefix_len())
    }
}

/// The immediate next hop to write for `nlri`, unless `resolved` is none or
/// writing it would take over the resolution it depends on. Selection excludes
/// such a route; this holds too while the table has changed and selection has
/// not yet run again.
fn usable<A: Family, R: ResolveImmediate>(
    resolver: &R,
    nlri: Nlri<A>,
    next_hop: A::NextHop,
    resolved: Option<Resolution>,
) -> Option<ImmediateNextHop> {
    let resolution = resolved?;
    let destination = A::address_of(nlri.prefix().ip());
    let taken_over = resolver.install_slot().is_some_and(|slot| {
        captures(
            slot,
            &resolution,
            destination,
            nlri.prefix_len(),
            A::address(next_hop),
        )
    });
    (!taken_over).then_some(resolution.next_hop)
}

/// Resolves `next_hop` and writes the unicast route for `nlri`, or removes the
/// prefix's BGP route when that cannot be done.
async fn install<A, W, R>(
    writer: &W,
    resolver: &R,
    book: &mut Unicasts<A>,
    nlri: Nlri<A>,
    next_hop: A::NextHop,
) -> Result<(), Unrecorded>
where
    A: Family,
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    use crate::metrics::FibOp;

    // A unicast route supersedes whatever null route was waiting.
    book.set_null_blocked(nlri, false);
    let previous = book.written(&nlri);
    let resolved = A::resolve(resolver, next_hop);
    let written = if let Some(via) = usable(resolver, nlri, next_hop, resolved) {
        match A::install(writer, nlri, via).await {
            Ok(()) => Written::Via(via),
            Err(e) if is_unrecorded(&e) => return Err(Unrecorded(e)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // The writer holds nothing here now.
                if previous != Some(Written::Blocked) {
                    book.failed(nlri, Failure::Blocked, Some(next_hop), None, Some(&e));
                    crate::metrics::on_fib_write_failed(A::AFI, FibOp::Install);
                }
                book.insert(
                    nlri,
                    Unicast {
                        next_hop,
                        written: Written::Blocked,
                    },
                );
                return Ok(());
            }
            Err(e) => {
                // Told of once; retries after a routing change are quieter.
                let gateway = via.gateway;
                if previous == Some(Written::Refused) {
                    tracing::debug!(prefix = %nlri, %next_hop, %gateway, "FIB install still failing: {e}");
                } else {
                    let next_hop = Some(next_hop);
                    book.failed(nlri, Failure::Refused, next_hop, Some(gateway), Some(&e));
                }
                crate::metrics::on_fib_write_failed(A::AFI, FibOp::Install);
                Written::Refused
            }
        }
    } else {
        if previous != Some(Written::Unresolved) {
            let failure = if resolver.is_this_host(A::address(next_hop)) {
                Failure::ThisHost
            } else {
                Failure::Unresolved
            };
            book.failed(nlri, failure, Some(next_hop), None, None);
        }
        Written::Unresolved
    };
    if written == Written::Unresolved {
        // Nothing was asked of the kernel, so what this route supersedes
        // (a unicast or a null route) has to be removed here.
        if let Err(e) = recorded(A::withdraw(writer, nlri).await)? {
            book.failed(nlri, Failure::Withdraw, None, None, Some(&e));
            crate::metrics::on_fib_write_failed(A::AFI, FibOp::Withdraw);
        }
    }
    book.insert(nlri, Unicast { next_hop, written });
    Ok(())
}

/// Writes the null route for `nlri` (RFC 7999), remembering it if another
/// route stands in the way.
async fn install_null<A, W>(
    writer: &W,
    book: &mut Unicasts<A>,
    nlri: Nlri<A>,
) -> Result<(), Unrecorded>
where
    A: Family,
    W: FibWrite + Sync,
{
    // It replaces whatever unicast route was asked for.
    book.remove(&nlri);
    let waiting = book.blocked_null.contains(&nlri);
    let result = recorded(A::install_null(writer, nlri).await)?;
    let blocked = matches!(&result, Err(e) if e.kind() == io::ErrorKind::AlreadyExists);
    if let Err(e) = &result {
        if !waiting {
            book.failed(nlri, Failure::Null, None, None, Some(e));
        }
        if !(waiting && blocked) {
            crate::metrics::on_fib_write_failed(A::AFI, crate::metrics::FibOp::Blackhole);
        }
    }
    book.set_null_blocked(nlri, blocked);
    Ok(())
}

/// Tries every blocked route of a family again.
async fn retry_blocked<A, W, R>(
    writer: &W,
    resolver: &R,
    book: &mut Unicasts<A>,
) -> Result<(), Unrecorded>
where
    A: Family,
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    let waiting: Vec<(Nlri<A>, A::NextHop)> = book
        .routes
        .iter()
        .filter(|(_, route)| route.written == Written::Blocked)
        .map(|(nlri, route)| (*nlri, route.next_hop))
        .collect();
    let null: Vec<Nlri<A>> = book.blocked_null.iter().copied().collect();
    let mut changes: Vec<Change> = waiting
        .iter()
        .map(|(nlri, next_hop)| planned_install(resolver, *nlri, *next_hop))
        .collect();
    changes.extend(
        null.iter()
            .map(|nlri| change(*nlri, Some(Forwarding::Blackhole))),
    );
    recorded(writer.prepare(&changes))?.ok();
    for (nlri, next_hop) in waiting {
        install(writer, resolver, book, nlri, next_hop).await?;
    }
    for nlri in null {
        install_null(writer, book, nlri).await?;
    }
    Ok(())
}

/// Tries again every route another one stood in the way of.
pub(crate) async fn retry_all_blocked<W, R>(
    writer: &W,
    resolver: &R,
    book: &mut RouteBook,
) -> Result<(), Unrecorded>
where
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    retry_blocked(writer, resolver, &mut book.v4).await?;
    retry_blocked(writer, resolver, &mut book.v6).await
}

impl RouteBook {
    fn any_blocked(&self) -> bool {
        self.v4.any_blocked() || self.v6.any_blocked()
    }

    /// Logs the summaries of failures that are due.
    fn log_due(&mut self) {
        self.v4.log.log_due();
        self.v6.log.log_due();
    }

    /// Logs every failure no line has told of.
    fn log_rest(&mut self) {
        self.v4.log.log_rest();
        self.v6.log.log_rest();
    }
}

/// Rewrites every unicast route whose immediate next hop is no longer what was
/// written, and retries those that are not installed. Each distinct
/// `NEXT_HOP` is looked up once.
async fn reresolve<A, W, R>(
    writer: &W,
    resolver: &R,
    book: &mut Unicasts<A>,
) -> Result<(), Unrecorded>
where
    A: Family,
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    let mut now: HashMap<A::NextHop, Option<Resolution>> = HashMap::new();
    let stale: Vec<(Nlri<A>, A::NextHop)> = book
        .routes
        .iter()
        .filter(|(nlri, route)| {
            let looked_up = *now
                .entry(route.next_hop)
                .or_insert_with(|| A::resolve(resolver, route.next_hop));
            let resolved = usable(resolver, **nlri, route.next_hop, looked_up);
            match route.written {
                Written::Via(via) => resolved != Some(via),
                Written::Unresolved => resolved.is_some(),
                Written::Refused | Written::Blocked => true,
            }
        })
        .map(|(nlri, route)| (*nlri, route.next_hop))
        .collect();
    let changes: Vec<Change> = stale
        .iter()
        .map(|(nlri, next_hop)| planned_install(resolver, *nlri, *next_hop))
        .collect();
    recorded(writer.prepare(&changes))?.ok();
    for (nlri, next_hop) in stale {
        install(writer, resolver, book, nlri, next_hop).await?;
    }
    Ok(())
}

/// Resolves again after a change of the resolving table.
pub(crate) async fn reresolve_all<W, R>(
    writer: &W,
    resolver: &R,
    book: &mut RouteBook,
) -> Result<(), Unrecorded>
where
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    reresolve(writer, resolver, &mut book.v4).await?;
    reresolve(writer, resolver, &mut book.v6).await
}

/// A write that was not made because it could not be recorded.
#[derive(Debug)]
pub(crate) struct Unrecorded(io::Error);

/// Separates a write that was never made from one that was made and failed.
fn recorded(result: io::Result<()>) -> Result<io::Result<()>, Unrecorded> {
    match result {
        Err(e) if is_unrecorded(&e) => Err(Unrecorded(e)),
        result => Ok(result),
    }
}

fn change<A: Family>(nlri: Nlri<A>, to: Option<Forwarding>) -> Change {
    Change {
        destination: A::address_of(nlri.prefix().ip()),
        prefix_len: nlri.prefix_len(),
        to,
    }
}

/// What installing `next_hop` for `nlri` will write, as far as can be told now.
fn planned_install<A: Family, R: ResolveImmediate>(
    resolver: &R,
    nlri: Nlri<A>,
    next_hop: A::NextHop,
) -> Change {
    let resolved = A::resolve(resolver, next_hop);
    let via = usable(resolver, nlri, next_hop, resolved);
    change(nlri, via.map(Forwarding::Via))
}

/// What a batch is about to change, for it to be recorded in one step.
fn planned<R: ResolveImmediate>(
    resolver: &R,
    v4: &HashMap<Nlri<Ipv4Addr>, PendingV4>,
    v6: &HashMap<Nlri<Ipv6Addr>, PendingV6>,
) -> Vec<Change> {
    let v4 = v4.iter().map(|(nlri, op)| match op {
        PendingV4::Install { next_hop } => planned_install(resolver, *nlri, *next_hop),
        PendingV4::Blackhole => change(*nlri, Some(Forwarding::Blackhole)),
        PendingV4::Withdraw | PendingV4::WithdrawBlackhole => change(*nlri, None),
    });
    let v6 = v6.iter().map(|(nlri, op)| match op {
        PendingV6::Install { next_hop } => planned_install(resolver, *nlri, *next_hop),
        PendingV6::Blackhole => change(*nlri, Some(Forwarding::Blackhole)),
        PendingV6::Withdraw | PendingV6::WithdrawBlackhole => change(*nlri, None),
    });
    v4.chain(v6).collect()
}

/// The operations of a batch that were not carried out.
#[derive(Default)]
pub(crate) struct Unwritten {
    pub(crate) v4: HashMap<Nlri<Ipv4Addr>, PendingV4>,
    pub(crate) v6: HashMap<Nlri<Ipv6Addr>, PendingV6>,
    /// Why, if anything is left.
    pub(crate) why: Option<io::Error>,
}

/// Apply one drained batch to the kernel FIB.
///
/// Extracted from the `spawn_writer` loop so it can be called directly in
/// tests without going through the tokio scheduler. Static dispatch via
/// `W: FibWrite` — no vtable.
pub(crate) async fn process_batch<W, R>(
    writer: &W,
    resolver: &R,
    book: &mut RouteBook,
    v4_batch: HashMap<Nlri<Ipv4Addr>, PendingV4>,
    v6_batch: HashMap<Nlri<Ipv6Addr>, PendingV6>,
) -> Unwritten
where
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    let mut unwritten = Unwritten::default();
    if let Err(e) = writer.prepare(&planned(resolver, &v4_batch, &v6_batch))
        && is_unrecorded(&e)
    {
        unwritten.v4 = v4_batch;
        unwritten.v6 = v6_batch;
        unwritten.why = Some(e);
        return unwritten;
    }
    // Once one write cannot be recorded, the rest wait with it.
    for (nlri, op) in v4_batch {
        if unwritten.why.is_none()
            && let Err(Unrecorded(e)) = apply_v4_op(writer, resolver, book, nlri, &op).await
        {
            unwritten.why = Some(e);
        }
        if unwritten.why.is_some() {
            unwritten.v4.insert(nlri, op);
        }
    }
    for (nlri, op) in v6_batch {
        if unwritten.why.is_none()
            && let Err(Unrecorded(e)) = apply_v6_op(writer, resolver, book, nlri, &op).await
        {
            unwritten.why = Some(e);
        }
        if unwritten.why.is_some() {
            unwritten.v6.insert(nlri, op);
        }
    }
    unwritten
}

async fn apply_v4_op<W, R>(
    writer: &W,
    resolver: &R,
    book: &mut RouteBook,
    nlri: Nlri<Ipv4Addr>,
    op: &PendingV4,
) -> Result<(), Unrecorded>
where
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    let (dst, prefix_len) = (nlri.prefix().ip(), nlri.prefix_len());
    match op {
        PendingV4::Install { next_hop } => {
            install(writer, resolver, &mut book.v4, nlri, *next_hop).await?;
        }
        PendingV4::Blackhole => {
            install_null(writer, &mut book.v4, nlri).await?;
        }
        PendingV4::Withdraw => {
            book.v4.remove(&nlri);
            book.v4.set_null_blocked(nlri, false);
            let result = recorded(writer.withdraw_v4(dst, prefix_len).await)?;
            if let Err(e) = &result {
                book.v4.failed(nlri, Failure::Withdraw, None, None, Some(e));
                crate::metrics::on_fib_write_failed("ipv4", crate::metrics::FibOp::Withdraw);
            }
        }
        PendingV4::WithdrawBlackhole => {
            book.v4.remove(&nlri);
            book.v4.set_null_blocked(nlri, false);
            let result = recorded(writer.withdraw_blackhole_v4(dst, prefix_len).await)?;
            if let Err(e) = &result {
                book.v4
                    .failed(nlri, Failure::WithdrawNull, None, None, Some(e));
                crate::metrics::on_fib_write_failed(
                    "ipv4",
                    crate::metrics::FibOp::WithdrawBlackhole,
                );
            }
        }
    }
    Ok(())
}

async fn apply_v6_op<W, R>(
    writer: &W,
    resolver: &R,
    book: &mut RouteBook,
    nlri: Nlri<Ipv6Addr>,
    op: &PendingV6,
) -> Result<(), Unrecorded>
where
    W: FibWrite + Sync,
    R: ResolveImmediate,
{
    let (dst, prefix_len) = (nlri.prefix().ip(), nlri.prefix_len());
    match op {
        PendingV6::Install { next_hop } => {
            install(writer, resolver, &mut book.v6, nlri, *next_hop).await?;
        }
        PendingV6::Blackhole => {
            install_null(writer, &mut book.v6, nlri).await?;
        }
        PendingV6::Withdraw => {
            book.v6.remove(&nlri);
            book.v6.set_null_blocked(nlri, false);
            let result = recorded(writer.withdraw_v6(dst, prefix_len).await)?;
            if let Err(e) = &result {
                book.v6.failed(nlri, Failure::Withdraw, None, None, Some(e));
                crate::metrics::on_fib_write_failed("ipv6", crate::metrics::FibOp::Withdraw);
            }
        }
        PendingV6::WithdrawBlackhole => {
            book.v6.remove(&nlri);
            book.v6.set_null_blocked(nlri, false);
            let result = recorded(writer.withdraw_blackhole_v6(dst, prefix_len).await)?;
            if let Err(e) = &result {
                book.v6
                    .failed(nlri, Failure::WithdrawNull, None, None, Some(e));
                crate::metrics::on_fib_write_failed(
                    "ipv6",
                    crate::metrics::FibOp::WithdrawBlackhole,
                );
            }
        }
    }
    Ok(())
}

fn spawn_writer<W, R>(
    writer: W,
    resolver: R,
    pending_v4: Arc<Mutex<HashMap<Nlri<Ipv4Addr>, PendingV4>>>,
    pending_v6: Arc<Mutex<HashMap<Nlri<Ipv6Addr>, PendingV6>>>,
    routing_changed: Arc<AtomicBool>,
    notify: Arc<Notify>,
    mut finish: mpsc::UnboundedReceiver<Finish>,
) -> JoinHandle<()>
where
    W: FibWrite + Send + Sync + 'static,
    R: ResolveImmediate,
{
    let mut task = WriterTask {
        writer,
        resolver,
        pending_v4,
        pending_v6,
        routing_changed,
        book: RouteBook::default(),
        frozen: None,
    };
    tokio::spawn(async move {
        let mut wait = BLOCKED_RETRY.0;
        let mut retry_at = tokio::time::Instant::now() + wait;
        let mut check_at = tokio::time::Instant::now() + RECORD_CHECK;
        loop {
            // The timers below wake the task at least every `RECOVERY_BACKOFF.1`.
            task.book.log_due();
            let frozen = task.frozen;
            let waiting = frozen.is_none() && (task.book.any_blocked() || task.writer.unfinished());
            // Each `async` block is there so that a timer is made only when
            // polled: `select!` evaluates a disabled branch's expression too.
            tokio::select! {
                // First: a stop that has been asked for is not put off by work.
                biased;
                Some(request) = finish.recv() => {
                    let outcome = task.finish(request.mode).await;
                    task.book.log_rest();
                    let _ = request.done.send(outcome);
                    return;
                }
                () = notify.notified(), if frozen.is_none() => task.run().await,
                () = async { tokio::time::sleep_until(retry_at).await }, if waiting => {
                    task.retry_blocked().await;
                    wait = (wait * 2).min(BLOCKED_RETRY.1);
                    retry_at = tokio::time::Instant::now() + wait;
                    continue;
                }
                () = async { tokio::time::sleep_until(check_at).await }, if frozen.is_none() => {
                    task.check_record();
                    check_at = tokio::time::Instant::now() + RECORD_CHECK;
                    continue;
                }
                () = async {
                    tokio::time::sleep_until(frozen.map_or(check_at, |f| f.retry_at)).await;
                }, if frozen.is_some() => task.recover().await,
            }
            // The first wait starts when something first has to be tried
            // again.
            if !waiting {
                wait = BLOCKED_RETRY.0;
                retry_at = tokio::time::Instant::now() + wait;
            }
        }
    })
}

/// A journal that cannot be written, and when to try rewriting it.
#[derive(Debug, Clone, Copy)]
struct Frozen {
    wait: Duration,
    retry_at: tokio::time::Instant,
}

/// What the writer task owns.
struct WriterTask<W, R> {
    writer: W,
    resolver: R,
    pending_v4: Arc<Mutex<HashMap<Nlri<Ipv4Addr>, PendingV4>>>,
    pending_v6: Arc<Mutex<HashMap<Nlri<Ipv6Addr>, PendingV6>>>,
    routing_changed: Arc<AtomicBool>,
    book: RouteBook,
    /// `Some` while changes cannot be recorded, so none are made.
    frozen: Option<Frozen>,
}

impl<W, R> WriterTask<W, R>
where
    W: FibWrite + Send + Sync + 'static,
    R: ResolveImmediate,
{
    /// Applies what is pending.
    async fn run(&mut self) {
        // Read before draining: a change flagged after this wakes the task
        // again.
        let changed = self.routing_changed.swap(false, Ordering::Acquire);
        // Drain both maps atomically so the event loop can keep writing new
        // entries while we process this batch.
        let v4_batch = std::mem::take(&mut *self.pending_v4.lock().unwrap());
        let v6_batch = std::mem::take(&mut *self.pending_v6.lock().unwrap());
        let unwritten = process_batch(
            &self.writer,
            &self.resolver,
            &mut self.book,
            v4_batch,
            v6_batch,
        )
        .await;
        if let Some(why) = unwritten.why {
            // Back to pending, unless something newer has been asked since.
            let mut pending = self.pending_v4.lock().unwrap();
            for (nlri, op) in unwritten.v4 {
                pending.entry(nlri).or_insert(op);
            }
            drop(pending);
            let mut pending = self.pending_v6.lock().unwrap();
            for (nlri, op) in unwritten.v6 {
                pending.entry(nlri).or_insert(op);
            }
            drop(pending);
            self.freeze(&why);
            return;
        }
        if changed
            && let Err(Unrecorded(why)) =
                reresolve_all(&self.writer, &self.resolver, &mut self.book).await
        {
            self.freeze(&why);
            return;
        }
        // A removal may have been made that could not be noted.
        self.check_record();
    }

    /// The last thing the task does: see [`FibManager::finish`].
    async fn finish(&mut self, mode: ShutdownMode) -> KernelOutcome {
        match mode {
            ShutdownMode::Retain => {
                // A journal that cannot be written means nothing can be: one
                // more try to rewrite it, which applies what waited if it
                // works.
                if self.frozen.is_some() {
                    self.recover().await;
                } else {
                    self.run().await;
                }
                // One more try at what failed, while it can still be made.
                if self.frozen.is_none() && (self.book.any_blocked() || self.writer.unfinished()) {
                    self.retry_blocked().await;
                }
                // What is still pending, or failed, the manager counts.
                KernelOutcome::Retained {
                    routes: self.routes_held().len(),
                    unapplied: 0,
                }
            }
            ShutdownMode::Withdraw => {
                self.pending_v4.lock().unwrap().clear();
                self.pending_v6.lock().unwrap().clear();
                self.withdraw_everything().await
            }
        }
    }

    /// Every prefix the writer has a route for: what it was asked to install,
    /// and what the writer itself says it holds (null routes among them).
    fn routes_held(&self) -> HashSet<(IpAddr, u8)> {
        let mut held: HashSet<(IpAddr, u8)> = self.writer.held_prefixes().into_iter().collect();
        held.extend(
            self.book
                .v4
                .routes
                .keys()
                .map(|n| (IpAddr::from(n.prefix().ip()), n.prefix_len())),
        );
        held.extend(
            self.book
                .v6
                .routes
                .keys()
                .map(|n| (IpAddr::from(n.prefix().ip()), n.prefix_len())),
        );
        held
    }

    async fn withdraw_everything(&mut self) -> KernelOutcome {
        let routes: Vec<(IpAddr, u8)> = self.routes_held().into_iter().collect();
        // One record for all of them, as a batch makes, rather than a sync per
        // route.
        let changes: Vec<Change> = routes
            .iter()
            .map(|&(destination, prefix_len)| Change {
                destination,
                prefix_len,
                to: None,
            })
            .collect();
        if let Err(e) = self.writer.prepare(&changes)
            && is_unrecorded(&e)
        {
            tracing::error!(
                routes = routes.len(),
                "kernel routes not removed at shutdown: {e}; the next start removes them"
            );
            return KernelOutcome::Withdrawn {
                removed: 0,
                failed: routes.len(),
            };
        }
        let (mut removed, mut failed) = (0, 0);
        let mut failures = FailureLog::default();
        for (destination, prefix_len) in routes {
            let result = match destination {
                IpAddr::V4(dst) => self.writer.withdraw_v4(dst, prefix_len).await,
                IpAddr::V6(dst) => self.writer.withdraw_v6(dst, prefix_len).await,
            };
            match result {
                Ok(()) => removed += 1,
                Err(e) => {
                    failed += 1;
                    failures.report(
                        afi_of(destination),
                        &Failed {
                            failure: Failure::AtShutdown,
                            prefix: &format_args!("{destination}/{prefix_len}"),
                            next_hop: None,
                            gateway: None,
                            error: Some(&e),
                        },
                    );
                }
            }
        }
        failures.log_rest();
        self.book.log_rest();
        self.book = RouteBook::default();
        KernelOutcome::Withdrawn { removed, failed }
    }

    async fn retry_blocked(&mut self) {
        if self.writer.unfinished()
            && let Err(why) = self.writer.cleanup().await
            && is_unrecorded(&why)
        {
            self.freeze(&why);
            return;
        }
        if let Err(Unrecorded(why)) =
            retry_all_blocked(&self.writer, &self.resolver, &mut self.book).await
        {
            self.freeze(&why);
        } else {
            self.check_record();
        }
    }

    fn check_record(&mut self) {
        if let Err(why) = self.writer.prepare(&[])
            && is_unrecorded(&why)
        {
            self.freeze(&why);
        }
    }

    fn freeze(&mut self, why: &io::Error) {
        tracing::error!(
            "{why}. No kernel route is changed until the journal can be written; what is \
             wanted is kept and applied then"
        );
        crate::metrics::set_fib_journal_failing(true);
        self.frozen = Some(Frozen {
            wait: RECOVERY_BACKOFF.0,
            retry_at: tokio::time::Instant::now() + RECOVERY_BACKOFF.0,
        });
    }

    /// Rewrites the journal and, if that works, applies everything that waited
    /// and resolves every route again.
    async fn recover(&mut self) {
        let Some(frozen) = self.frozen else { return };
        if let Err(e) = self.writer.recover() {
            let wait = (frozen.wait * 2).min(RECOVERY_BACKOFF.1);
            tracing::debug!(?wait, "the journal still cannot be written: {e}");
            self.frozen = Some(Frozen {
                wait,
                retry_at: tokio::time::Instant::now() + wait,
            });
            return;
        }
        tracing::info!("the kernel route journal can be written again; applying what waited");
        crate::metrics::set_fib_journal_failing(false);
        self.frozen = None;
        self.routing_changed.store(true, Ordering::Release);
        self.run().await;
    }
}

// ── Kernel FIB status logging ────────────────────────────────────────────────

/// A health transition worth a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FibStatusEvent {
    /// The first dump completed.
    Loaded,
    /// The snapshot may be stale, or the reason it is changed.
    Degraded { cause: DegradedCause, attempts: u32 },
    /// Still degraded for the same reason after `attempts` retries. Emitted
    /// when the retry count reaches 4, 8, 16, …, so a long outage keeps
    /// showing up in the log without one line per retry.
    StillDegraded {
        cause: DegradedCause,
        attempts: u32,
        since: Instant,
    },
    /// The snapshot mirrors the kernel again. `after` is how long it was
    /// degraded; `None` when the status channel coalesced the whole episode
    /// (only the resync count shows it happened).
    Recovered {
        after: Option<Duration>,
        attempts: u32,
    },
}

/// Retry counts at or above this, at each power of two, repeat the warning.
const FIRST_REMINDER: u32 = 4;

/// Whether becoming stale for this reason is part of normal running, and so not
/// worth a WARN until retries fail too: the table changed in a way that has to
/// be read again. On a host with containers that can be every few seconds.
fn is_routine(cause: DegradedCause, attempts: u32) -> bool {
    attempts < FIRST_REMINDER
        && matches!(
            cause,
            DegradedCause::RoutesFlushed | DegradedCause::DumpInconsistent
        )
}

/// The number of bits needed to write `n`; grows by one at each power of two.
fn bit_length(n: u32) -> u32 {
    u32::BITS - n.leading_zeros()
}

/// The log-worthy transition between two observed `(health, resyncs)`
/// states, if any.
pub(crate) fn fib_status_event(
    previous: (SnapshotHealth, u64),
    current: (SnapshotHealth, u64),
) -> Option<FibStatusEvent> {
    let ((prev, prev_resyncs), (cur, resyncs)) = (previous, current);
    match (prev, cur) {
        (SnapshotHealth::Starting, SnapshotHealth::Ready { .. }) => Some(FibStatusEvent::Loaded),
        (
            SnapshotHealth::Degraded {
                since, attempts, ..
            },
            SnapshotHealth::Ready { since: ready },
        ) => Some(FibStatusEvent::Recovered {
            after: Some(ready.saturating_duration_since(since)),
            attempts,
        }),
        (SnapshotHealth::Ready { .. }, SnapshotHealth::Ready { .. }) if resyncs > prev_resyncs => {
            Some(FibStatusEvent::Recovered {
                after: None,
                attempts: 0,
            })
        }
        (
            SnapshotHealth::Degraded {
                cause: was,
                attempts: before,
                ..
            },
            SnapshotHealth::Degraded {
                cause,
                attempts,
                since,
            },
        ) if was == cause => (attempts >= FIRST_REMINDER
            && bit_length(attempts) > bit_length(before))
        .then_some(FibStatusEvent::StillDegraded {
            cause,
            attempts,
            since,
        }),
        (
            _,
            SnapshotHealth::Degraded {
                cause, attempts, ..
            },
        ) => Some(FibStatusEvent::Degraded { cause, attempts }),
        _ => None,
    }
}

/// Feeds every log-worthy transition of a status channel to `emit`, until the
/// channel closes.
///
/// The value the receiver holds on entry is treated as a transition from
/// `Starting`, so a status published before this task first runs (the
/// supervisor may already be degraded, or loaded) is not lost.
pub(crate) async fn watch_fib_status<T>(
    mut status: watch::Receiver<T>,
    observe: impl Fn(&T) -> (SnapshotHealth, u64),
    mut emit: impl FnMut(FibStatusEvent, &T),
) {
    let mut previous = (SnapshotHealth::Starting, 0);
    loop {
        let current = observe(&status.borrow_and_update());
        if let Some(event) = fib_status_event(previous, current) {
            emit(event, &status.borrow());
        }
        previous = current;
        if status.changed().await.is_err() {
            return;
        }
    }
}

/// Logs the kernel FIB snapshot's health transitions until the status
/// channel closes.
pub(crate) async fn log_fib_status(status: watch::Receiver<FibStatus>) {
    watch_fib_status(status, |s| (s.health(), s.resyncs()), log_fib_event).await;
}

/// Publishes the kernel FIB snapshot's counts until the status channel closes.
/// They are totals, so an update the channel coalesced is not lost.
pub(crate) async fn publish_fib_status(mut status: watch::Receiver<FibStatus>) {
    loop {
        let now = *status.borrow_and_update();
        crate::metrics::set_fib_snapshot_counts(now.losses(), now.resyncs(), now.checks());
        if status.changed().await.is_err() {
            return;
        }
    }
}

fn log_fib_event(event: FibStatusEvent, status: &FibStatus) {
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    match event {
        FibStatusEvent::Loaded => tracing::info!("kernel FIB snapshot loaded"),
        FibStatusEvent::Degraded { cause, attempts } if is_routine(cause, attempts) => {
            tracing::info!(%cause, attempts, "kernel FIB snapshot is being read again");
        }
        // Nothing is known yet, so there is no last state to answer from.
        FibStatusEvent::Degraded { cause, attempts } if status.resyncs() == 0 => tracing::warn!(
            %cause,
            attempts,
            "the kernel FIB has not been read; no next hop resolves through it until it is"
        ),
        FibStatusEvent::Degraded { cause, attempts } => tracing::warn!(
            %cause,
            attempts,
            losses = status.losses(),
            "kernel FIB snapshot may be stale; next-hop reachability answers from \
             the last known state while it resynchronizes"
        ),
        FibStatusEvent::StillDegraded {
            cause,
            attempts,
            since,
        } => tracing::warn!(
            %cause,
            attempts,
            degraded_ms = ms(since.elapsed()),
            losses = status.losses(),
            "kernel FIB snapshot still stale; resynchronization keeps failing"
        ),
        FibStatusEvent::Recovered { after, attempts } => tracing::info!(
            after_ms = after.map(ms),
            attempts,
            losses = status.losses(),
            resyncs = status.resyncs(),
            "kernel FIB snapshot resynchronized"
        ),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, target_os = "linux"))]
mod kernel_tests;

#[cfg(test)]
mod error_path_tests;
#[cfg(test)]
mod failure_log_tests;

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io,
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use ironbgp_rib::{BestPathChange, RouteBuilder};
    use ironbgp_sys::FibWrite;
    use ironbgp_types::{AsPath, NextHop, Nlri, Origin};
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use ironbgp_sys::fib::ImmediateNextHop;

    use super::{
        ApplyFibChange, FibManager, Ipv6NextHop, NextHopAsGateway, PendingV4, PendingV6, RouteBook,
    };

    /// One batch against a writer that has installed nothing yet.
    async fn process_batch<W: FibWrite + Sync>(
        writer: &W,
        v4: HashMap<Nlri<Ipv4Addr>, PendingV4>,
        v6: HashMap<Nlri<Ipv6Addr>, PendingV6>,
    ) {
        let mut book = RouteBook::default();
        super::process_batch(writer, &NextHopAsGateway, &mut book, v4, v6).await;
    }

    /// `(metric_name, sorted_labels) -> DebugValue`, as returned by `capture`.
    type MetricsSnapshot = HashMap<(String, Vec<(String, String)>), DebugValue>;

    /// Runs `f` against a fresh, isolated recorder and returns every emitted
    /// metric. Duplicated from `metrics.rs`'s private `capture()` —
    /// `metrics-util` is already a workspace dev-dependency, and this is
    /// simpler than exporting a private test helper across module boundaries.
    fn capture(f: impl FnOnce()) -> MetricsSnapshot {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, f);
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(composite_key, _unit, _desc, value)| {
                let key = composite_key.key();
                let mut labels: Vec<(String, String)> = key
                    .labels()
                    .map(|l| (l.key().to_string(), l.value().to_string()))
                    .collect();
                labels.sort();
                ((key.name().to_string(), labels), value)
            })
            .collect()
    }

    // ── MockFibWriter ─────────────────────────────────────────────────────────

    #[derive(Debug, Default, Clone)]
    struct Calls {
        installed_v4: Vec<(Ipv4Addr, u8, Ipv4Addr)>,
        withdrawn_v4: Vec<(Ipv4Addr, u8)>,
        installed_v6: Vec<(Ipv6Addr, u8, Ipv6Addr)>,
        withdrawn_v6: Vec<(Ipv6Addr, u8)>,
        blackhole_v4: Vec<(Ipv4Addr, u8)>,
        blackhole_v6: Vec<(Ipv6Addr, u8)>,
    }

    /// A `FibWrite` implementation that records every call for inspection.
    /// Static dispatch — no vtable. Returns `impl Future` via `async fn`.
    #[derive(Clone)]
    struct MockFibWriter {
        calls: Arc<Mutex<Calls>>,
        fail_v4: bool,
        fail_v6: bool,
        /// Makes *every* op fail, including ones `fail_v4`/`fail_v6` don't
        /// gate today (`withdraw_v4`, both blackhole install ops, both
        /// blackhole withdraw ops) — used only by the kernel write metrics
        /// tests, which need to force a failure on every op in isolation.
        fail_all: bool,
    }

    impl MockFibWriter {
        fn new() -> (Self, Arc<Mutex<Calls>>) {
            let calls = Arc::new(Mutex::new(Calls::default()));
            (
                Self {
                    calls: Arc::clone(&calls),
                    fail_v4: false,
                    fail_v6: false,
                    fail_all: false,
                },
                calls,
            )
        }

        fn failing() -> (Self, Arc<Mutex<Calls>>) {
            let (mut w, calls) = Self::new();
            w.fail_v4 = true;
            (w, calls)
        }

        fn failing_v6() -> (Self, Arc<Mutex<Calls>>) {
            let (mut w, calls) = Self::new();
            w.fail_v6 = true;
            (w, calls)
        }

        fn failing_all() -> (Self, Arc<Mutex<Calls>>) {
            let (mut w, calls) = Self::new();
            w.fail_all = true;
            (w, calls)
        }
    }

    impl FibWrite for MockFibWriter {
        async fn install_v4(
            &self,
            dst: Ipv4Addr,
            prefix_len: u8,
            next_hop: ImmediateNextHop,
        ) -> std::io::Result<()> {
            let std::net::IpAddr::V4(gateway) = next_hop.gateway else {
                panic!("an IPv4 gateway");
            };
            if self.fail_all || self.fail_v4 {
                return Err(std::io::Error::other("mock install_v4 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .installed_v4
                .push((dst, prefix_len, gateway));
            Ok(())
        }

        async fn withdraw_v4(&self, dst: Ipv4Addr, prefix_len: u8) -> std::io::Result<()> {
            if self.fail_all {
                return Err(std::io::Error::other("mock withdraw_v4 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .withdrawn_v4
                .push((dst, prefix_len));
            Ok(())
        }

        async fn install_v6(
            &self,
            dst: Ipv6Addr,
            prefix_len: u8,
            next_hop: ImmediateNextHop,
        ) -> std::io::Result<()> {
            let std::net::IpAddr::V6(gateway) = next_hop.gateway else {
                panic!("an IPv6 gateway");
            };
            if self.fail_all || self.fail_v6 {
                return Err(std::io::Error::other("mock install_v6 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .installed_v6
                .push((dst, prefix_len, gateway));
            Ok(())
        }

        async fn withdraw_v6(&self, dst: Ipv6Addr, prefix_len: u8) -> std::io::Result<()> {
            if self.fail_all || self.fail_v6 {
                return Err(std::io::Error::other("mock withdraw_v6 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .withdrawn_v6
                .push((dst, prefix_len));
            Ok(())
        }

        async fn install_blackhole_v4(&self, dst: Ipv4Addr, prefix_len: u8) -> std::io::Result<()> {
            if self.fail_all {
                return Err(std::io::Error::other("mock install_blackhole_v4 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .blackhole_v4
                .push((dst, prefix_len));
            Ok(())
        }

        async fn withdraw_blackhole_v4(
            &self,
            dst: Ipv4Addr,
            prefix_len: u8,
        ) -> std::io::Result<()> {
            if self.fail_all {
                return Err(std::io::Error::other("mock withdraw_blackhole_v4 failure"));
            }
            // Reuse withdrawn_v4 for withdraw — distinguish by checking blackhole_v4 absence.
            self.calls
                .lock()
                .unwrap()
                .withdrawn_v4
                .push((dst, prefix_len));
            Ok(())
        }

        async fn install_blackhole_v6(&self, dst: Ipv6Addr, prefix_len: u8) -> std::io::Result<()> {
            if self.fail_all {
                return Err(std::io::Error::other("mock install_blackhole_v6 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .blackhole_v6
                .push((dst, prefix_len));
            Ok(())
        }

        async fn withdraw_blackhole_v6(
            &self,
            dst: Ipv6Addr,
            prefix_len: u8,
        ) -> std::io::Result<()> {
            if self.fail_all {
                return Err(std::io::Error::other("mock withdraw_blackhole_v6 failure"));
            }
            self.calls
                .lock()
                .unwrap()
                .withdrawn_v6
                .push((dst, prefix_len));
            Ok(())
        }
    }

    // ── The writer task: coalescing (issue #266) ─────────────────────────────
    //
    // `ModelKernel` keeps the `FibWrite` contract: each call sets a prefix's
    // state whatever it was. That the Linux adapter keeps it is checked against
    // a real kernel in `crates/ironbgp-sys/tests/kernel_fib_netns.rs`, and the
    // writer over that adapter in `fib::kernel_tests`.

    mod coalescing {
        use std::{
            collections::BTreeMap,
            io,
            net::{IpAddr, Ipv4Addr, Ipv6Addr},
            sync::{Arc, Mutex},
        };

        use ironbgp_rib::BestPathChange;
        use ironbgp_sys::FibWrite;
        use proptest::prelude::*;

        use super::{
            ApplyFibChange, FibManager, ImmediateNextHop, NextHopAsGateway, nlri4, nlri6, route4,
            route6,
        };

        /// What the model holds for a prefix. No entry is no route.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Held {
            Via(IpAddr),
            Null,
        }

        type Table = BTreeMap<IpAddr, Held>;

        #[derive(Clone, Default)]
        struct ModelKernel(Arc<Mutex<Table>>);

        impl ModelKernel {
            fn set(&self, dst: impl Into<IpAddr>, route: Option<Held>) {
                let mut table = self.0.lock().unwrap();
                match route {
                    Some(route) => table.insert(dst.into(), route),
                    None => table.remove(&dst.into()),
                };
            }
        }

        impl FibWrite for ModelKernel {
            async fn install_v4(
                &self,
                dst: Ipv4Addr,
                _: u8,
                next_hop: ImmediateNextHop,
            ) -> io::Result<()> {
                self.set(dst, Some(Held::Via(next_hop.gateway)));
                Ok(())
            }
            async fn withdraw_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
                self.set(dst, None);
                Ok(())
            }
            async fn install_v6(
                &self,
                dst: Ipv6Addr,
                _: u8,
                next_hop: ImmediateNextHop,
            ) -> io::Result<()> {
                self.set(dst, Some(Held::Via(next_hop.gateway)));
                Ok(())
            }
            async fn withdraw_v6(&self, dst: Ipv6Addr, _: u8) -> io::Result<()> {
                self.set(dst, None);
                Ok(())
            }
            async fn install_blackhole_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
                self.set(dst, Some(Held::Null));
                Ok(())
            }
            async fn withdraw_blackhole_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
                self.set(dst, None);
                Ok(())
            }
            async fn install_blackhole_v6(&self, dst: Ipv6Addr, _: u8) -> io::Result<()> {
                self.set(dst, Some(Held::Null));
                Ok(())
            }
            async fn withdraw_blackhole_v6(&self, dst: Ipv6Addr, _: u8) -> io::Result<()> {
                self.set(dst, None);
                Ok(())
            }
        }

        #[derive(Debug, Clone, Copy)]
        enum Op {
            Announce(u8),
            Withdraw,
            Blackhole,
            WithdrawBlackhole,
        }

        #[derive(Debug, Clone, Copy)]
        struct Step {
            v6: bool,
            prefix: u8,
            op: Op,
            /// Whether the writer task gets to run after this operation.
            writer_runs: bool,
        }

        fn step() -> impl Strategy<Value = Step> {
            let op = prop_oneof![
                (1u8..3).prop_map(Op::Announce),
                Just(Op::Withdraw),
                Just(Op::Blackhole),
                Just(Op::WithdrawBlackhole),
            ];
            (any::<bool>(), 0u8..3, op, any::<bool>()).prop_map(|(v6, prefix, op, writer_runs)| {
                Step {
                    v6,
                    prefix,
                    op,
                    writer_runs,
                }
            })
        }

        /// Makes the call and records in `intended` what it asks for.
        fn apply(fib: &FibManager, intended: &mut Table, step: Step) {
            let (dst, gw): (IpAddr, Option<IpAddr>) = if step.v6 {
                let prefix = format!("2001:db8:{}::/48", step.prefix);
                let nlri = nlri6(&prefix);
                let gateway = match step.op {
                    Op::Announce(n) => Some(format!("fd00::{n}")),
                    _ => None,
                };
                match step.op {
                    Op::Announce(_) => {
                        let route = route6(&prefix, gateway.as_deref().unwrap());
                        fib.apply_v6(BestPathChange::Announced(nlri, route));
                    }
                    Op::Withdraw => fib.apply_v6(BestPathChange::Withdrawn(nlri)),
                    Op::Blackhole => fib.apply_blackhole_v6(nlri),
                    Op::WithdrawBlackhole => fib.withdraw_blackhole_v6(nlri),
                }
                (
                    nlri.prefix().ip().into(),
                    gateway.map(|g| g.parse().unwrap()),
                )
            } else {
                let prefix = format!("10.{}.0.0/16", step.prefix);
                let nlri = nlri4(&prefix);
                let gateway = match step.op {
                    Op::Announce(n) => Some(format!("192.0.2.{n}")),
                    _ => None,
                };
                match step.op {
                    Op::Announce(_) => {
                        let route = route4(&prefix, gateway.as_deref().unwrap());
                        fib.apply_v4(BestPathChange::Announced(nlri, route));
                    }
                    Op::Withdraw => fib.apply_v4(BestPathChange::Withdrawn(nlri)),
                    Op::Blackhole => fib.apply_blackhole_v4(nlri),
                    Op::WithdrawBlackhole => fib.withdraw_blackhole_v4(nlri),
                }
                (
                    nlri.prefix().ip().into(),
                    gateway.map(|g| g.parse().unwrap()),
                )
            };
            match step.op {
                Op::Announce(_) => intended.insert(dst, Held::Via(gw.expect("a gateway"))),
                Op::Blackhole => intended.insert(dst, Held::Null),
                Op::Withdraw | Op::WithdrawBlackhole => intended.remove(&dst),
            };
        }

        /// Runs the writer task until it has written everything queued. The
        /// model never suspends, so one turn drains a batch.
        async fn settle(fib: &FibManager) {
            tokio::task::yield_now().await;
            while !(fib.pending_v4_snapshot().is_empty() && fib.pending_v6_snapshot().is_empty()) {
                tokio::task::yield_now().await;
            }
        }

        proptest! {
            /// However the writer's turns fall between operations, the kernel
            /// ends as the last operation on each prefix intends.
            #[test]
            fn prop_the_writer_converges_on_the_last_operation(
                steps in proptest::collection::vec(step(), 1..40),
            ) {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let kernel = ModelKernel::default();
                    let fib = FibManager::new(kernel.clone(), NextHopAsGateway);
                    let mut intended = Table::new();
                    for step in steps {
                        apply(&fib, &mut intended, step);
                        if step.writer_runs {
                            settle(&fib).await;
                        }
                    }
                    settle(&fib).await;
                    prop_assert_eq!(&*kernel.0.lock().unwrap(), &intended);
                    Ok(())
                })?;
            }
        }
    }

    // ── The immediate next hop (RFC 4271 §5.1.3, §9.1.2; issue #299) ─────────

    mod immediate_next_hop {
        use std::{
            collections::HashMap,
            net::{IpAddr, Ipv4Addr, Ipv6Addr},
            sync::{Arc, Mutex},
        };

        use ironbgp_sys::fib::InterfaceIndex;
        use ironbgp_types::Nlri;

        use ironbgp_sys::fib::Resolution;

        use super::super::{InstallSlot, ResolveImmediate, reresolve_all};
        use super::{
            ImmediateNextHop, Ipv6NextHop, MockFibWriter, PendingV4, PendingV6, RouteBook, nlri4,
            nlri6,
        };

        /// A routing table a test edits: `NEXT_HOP` to immediate next hop.
        #[derive(Clone, Default)]
        struct Table(Arc<Mutex<HashMap<IpAddr, ImmediateNextHop>>>);

        impl Table {
            fn route(&self, next_hop: &str, gateway: &str) {
                let via = ImmediateNextHop {
                    gateway: gateway.parse().unwrap(),
                    interface: InterfaceIndex::new(7),
                    onlink: false,
                };
                self.0
                    .lock()
                    .unwrap()
                    .insert(next_hop.parse().unwrap(), via);
            }

            fn lose(&self, next_hop: &str) {
                self.0.lock().unwrap().remove(&next_hop.parse().unwrap());
            }
        }

        impl Table {
            fn get(&self, next_hop: IpAddr) -> Option<Resolution> {
                let next_hop = *self.0.lock().unwrap().get(&next_hop)?;
                Some(Resolution {
                    next_hop,
                    matched_len: 24,
                    attached: false,
                    route: None,
                })
            }
        }

        impl ResolveImmediate for Table {
            fn resolve_v4(&self, next_hop: Ipv4Addr) -> Option<Resolution> {
                self.get(next_hop.into())
            }

            fn resolve_v6(&self, next_hop: Ipv6NextHop) -> Option<Resolution> {
                self.get(next_hop.address.into())
            }

            fn install_slot(&self) -> Option<InstallSlot> {
                None
            }
        }

        const NEXT_HOP: &str = "192.0.2.10";

        fn install_v4(prefix: &str) -> HashMap<Nlri<Ipv4Addr>, PendingV4> {
            HashMap::from([(
                nlri4(prefix),
                PendingV4::Install {
                    next_hop: NEXT_HOP.parse().unwrap(),
                },
            )])
        }

        fn address(a: &str) -> Ipv4Addr {
            a.parse().unwrap()
        }

        async fn batch(
            writer: &MockFibWriter,
            table: &Table,
            book: &mut RouteBook,
            v4: HashMap<Nlri<Ipv4Addr>, PendingV4>,
        ) {
            super::super::process_batch(writer, table, book, v4, HashMap::new()).await;
        }

        /// A route whose next hop is lost is removed from the kernel. If that
        /// fails the kernel still forwards on it, so the failure is counted
        /// and the prefix stays outstanding, which readiness reports.
        #[test]
        fn a_removal_that_fails_when_the_next_hop_is_lost_is_reported() {
            use crate::supervision::fib::{FibFailures, ObservedFibWriter};

            let table = Table::default();
            table.route(NEXT_HOP, "10.0.0.9");
            let failures = FibFailures::default();
            let observed = |writer| ObservedFibWriter {
                writer,
                failures: failures.clone(),
            };
            let (works, _) = MockFibWriter::new();
            let (fails, _) = MockFibWriter::failing_all();
            let (works, fails) = (observed(works), observed(fails));
            let mut book = RouteBook::default();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let mut write = |writer| {
                let batch = install_v4("10.0.0.0/8");
                let write =
                    super::super::process_batch(writer, &table, &mut book, batch, HashMap::new());
                super::capture(|| drop(runtime.block_on(write)))
            };
            let removals_failed = |snap| match super::fib_failure_counter(&snap, "ipv4", "withdraw")
            {
                Some(super::DebugValue::Counter(n)) => *n,
                None => 0,
                Some(other) => panic!("a counter, not {other:?}"),
            };

            assert_eq!(removals_failed(write(&works)), 0);
            assert_eq!(failures.describe(), None, "installed");
            table.lose(NEXT_HOP);
            assert_eq!(removals_failed(write(&fails)), 1);
            assert_eq!(
                failures.describe().as_deref(),
                Some("1 prefixes not applied to the kernel")
            );
        }

        #[tokio::test]
        async fn the_kernel_is_given_the_immediate_next_hop_of_both_families() {
            let (writer, calls) = MockFibWriter::new();
            let table = Table::default();
            table.route(NEXT_HOP, "10.0.0.9");
            table.route("2001:db8:c2::10", "fd00::9");
            let v6 = HashMap::from([(
                nlri6("2001:db8:1::/48"),
                PendingV6::Install {
                    next_hop: "2001:db8:c2::10".parse::<Ipv6Addr>().unwrap().into(),
                },
            )]);
            let mut book = RouteBook::default();
            super::super::process_batch(
                &writer,
                &table,
                &mut book,
                install_v4("100.64.1.0/24"),
                v6,
            )
            .await;
            let calls = calls.lock().unwrap();
            assert_eq!(
                calls.installed_v4,
                [(address("100.64.1.0"), 24, address("10.0.0.9"))]
            );
            assert_eq!(
                calls.installed_v6[0].2,
                "fd00::9".parse::<Ipv6Addr>().unwrap()
            );
        }

        /// §9.1.2: a changed immediate next hop is acted on although the best
        /// path, and so `NEXT_HOP`, stand.
        #[tokio::test]
        async fn a_routing_change_rewrites_exactly_what_it_moved() {
            let (writer, calls) = MockFibWriter::new();
            let table = Table::default();
            table.route(NEXT_HOP, "10.0.0.9");
            let mut book = RouteBook::default();
            batch(&writer, &table, &mut book, install_v4("100.64.1.0/24")).await;

            // An unrelated change writes nothing.
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(calls.lock().unwrap().installed_v4.len(), 1);

            table.route(NEXT_HOP, "10.0.0.8");
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(
                calls.lock().unwrap().installed_v4[1],
                (address("100.64.1.0"), 24, address("10.0.0.8"))
            );

            // Unresolvable: the route leaves the kernel, and returns with it.
            table.lose(NEXT_HOP);
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(calls.lock().unwrap().withdrawn_v4.len(), 1);
            assert_eq!(book.v4.uninstalled, 1);
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(calls.lock().unwrap().withdrawn_v4.len(), 1, "once");

            table.route(NEXT_HOP, "10.0.0.9");
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(calls.lock().unwrap().installed_v4.len(), 3);
            assert_eq!(book.v4.uninstalled, 0);
        }

        #[tokio::test]
        async fn a_route_that_never_resolved_is_installed_when_it_does() {
            let (writer, calls) = MockFibWriter::new();
            let table = Table::default();
            let mut book = RouteBook::default();
            batch(&writer, &table, &mut book, install_v4("100.64.1.0/24")).await;
            assert!(calls.lock().unwrap().installed_v4.is_empty());
            // Whatever the prefix held before must not stay.
            assert_eq!(calls.lock().unwrap().withdrawn_v4.len(), 1);
            assert_eq!(book.v4.uninstalled, 1);

            table.route(NEXT_HOP, "10.0.0.9");
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(calls.lock().unwrap().installed_v4.len(), 1);
            assert_eq!(book.v4.uninstalled, 0);
        }

        #[tokio::test]
        async fn a_refused_route_is_counted_and_tried_again() {
            let (refusing, _) = MockFibWriter::failing();
            let table = Table::default();
            table.route(NEXT_HOP, "10.0.0.9");
            let mut book = RouteBook::default();
            batch(&refusing, &table, &mut book, install_v4("100.64.1.0/24")).await;
            assert_eq!(book.v4.uninstalled, 1);

            let (writer, calls) = MockFibWriter::new();
            reresolve_all(&writer, &table, &mut book).await.unwrap();
            assert_eq!(calls.lock().unwrap().installed_v4.len(), 1);
            assert_eq!(book.v4.uninstalled, 0);
        }

        /// A prefix whose route was withdrawn or replaced by an RFC 7999 null
        /// route is no longer the writer's to rewrite.
        #[tokio::test]
        async fn a_routing_change_leaves_withdrawn_and_null_routed_prefixes_alone() {
            for op in [PendingV4::Withdraw, PendingV4::Blackhole] {
                let (writer, calls) = MockFibWriter::new();
                let table = Table::default();
                table.route(NEXT_HOP, "10.0.0.9");
                let mut book = RouteBook::default();
                batch(&writer, &table, &mut book, install_v4("100.64.1.0/24")).await;
                let then = HashMap::from([(nlri4("100.64.1.0/24"), op.clone())]);
                batch(&writer, &table, &mut book, then).await;

                table.route(NEXT_HOP, "10.0.0.8");
                reresolve_all(&writer, &table, &mut book).await.unwrap();
                assert_eq!(calls.lock().unwrap().installed_v4.len(), 1, "{op:?}");
                assert_eq!(book.v4.uninstalled, 0, "{op:?}");
            }
        }

        /// The writer task acts on `on_routing_change`.
        #[tokio::test]
        async fn the_writer_task_resolves_again_when_told() {
            use ironbgp_rib::BestPathChange;

            use super::super::{ApplyFibChange, FibManager};

            let (writer, calls) = MockFibWriter::new();
            let table = Table::default();
            table.route(NEXT_HOP, "10.0.0.9");
            let fib = FibManager::new(writer, table.clone());
            fib.apply_v4(BestPathChange::Announced(
                nlri4("100.64.1.0/24"),
                super::route4("100.64.1.0/24", NEXT_HOP),
            ));
            while calls.lock().unwrap().installed_v4.is_empty() {
                tokio::task::yield_now().await;
            }
            table.route(NEXT_HOP, "10.0.0.8");
            fib.on_routing_change();
            while calls.lock().unwrap().installed_v4.len() < 2 {
                tokio::task::yield_now().await;
            }
            assert_eq!(calls.lock().unwrap().installed_v4[1].2, address("10.0.0.8"));
        }
    }

    // ── Another source's route (RFC 4271 §3.2: not overridden) ───────────────

    mod blocked {
        use std::{
            io,
            net::{Ipv4Addr, Ipv6Addr},
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            },
            time::Duration,
        };

        use ironbgp_rib::BestPathChange;
        use ironbgp_sys::FibWrite;

        use super::{
            ApplyFibChange, FibManager, ImmediateNextHop, NextHopAsGateway, nlri4, route4,
        };

        /// A kernel where another route may hold every prefix.
        #[derive(Clone, Default)]
        struct Contested {
            taken: Arc<AtomicBool>,
            attempts: Arc<Mutex<Vec<tokio::time::Instant>>>,
            /// What the writer holds: `false` a unicast route, `true` a null one.
            held: Arc<Mutex<Option<bool>>>,
        }

        impl Contested {
            fn write(&self, null: bool) -> io::Result<()> {
                self.attempts
                    .lock()
                    .unwrap()
                    .push(tokio::time::Instant::now());
                if self.taken.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                *self.held.lock().unwrap() = Some(null);
                Ok(())
            }

            fn clear(&self) {
                *self.held.lock().unwrap() = None;
            }

            fn attempts(&self) -> usize {
                self.attempts.lock().unwrap().len()
            }

            fn held(&self) -> Option<bool> {
                *self.held.lock().unwrap()
            }
        }

        impl FibWrite for Contested {
            async fn install_v4(&self, _: Ipv4Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
                self.write(false)
            }
            async fn install_v6(&self, _: Ipv6Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
                self.write(false)
            }
            async fn withdraw_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
                self.clear();
                Ok(())
            }
            async fn withdraw_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
                self.clear();
                Ok(())
            }
            async fn install_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
                self.write(true)
            }
            async fn install_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
                self.write(true)
            }
            async fn withdraw_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
                self.clear();
                Ok(())
            }
            async fn withdraw_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
                self.clear();
                Ok(())
            }
        }

        const PREFIX: &str = "100.64.1.0/24";

        fn manager(taken: bool) -> (FibManager, Contested) {
            let kernel = Contested::default();
            kernel.taken.store(taken, Ordering::Relaxed);
            (FibManager::new(kernel.clone(), NextHopAsGateway), kernel)
        }

        fn announce(fib: &FibManager) {
            fib.apply_v4(BestPathChange::Announced(
                nlri4(PREFIX),
                route4(PREFIX, "192.0.2.1"),
            ));
        }

        async fn after(wait: Duration) {
            tokio::time::sleep(wait).await;
        }

        /// The other route going away need not be signalled, so a blocked
        /// route is tried again on a timer, ever less often.
        #[tokio::test(start_paused = true)]
        async fn a_blocked_route_installs_once_the_other_route_has_gone() {
            let (fib, kernel) = manager(true);
            announce(&fib);
            after(Duration::from_secs(120)).await;
            assert_eq!(kernel.held(), None);
            let times = kernel.attempts.lock().unwrap().clone();
            let gaps: Vec<u64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
            assert_eq!(gaps, [1, 2, 4, 8, 16, 30, 30]);

            kernel.taken.store(false, Ordering::Relaxed);
            after(Duration::from_secs(31)).await;
            assert_eq!(kernel.held(), Some(false));
            let settled = kernel.attempts();
            after(Duration::from_secs(120)).await;
            assert_eq!(kernel.attempts(), settled, "nothing left to retry");
        }

        #[tokio::test(start_paused = true)]
        async fn a_blocked_null_route_installs_once_the_other_route_has_gone() {
            let (fib, kernel) = manager(true);
            fib.apply_blackhole_v4(nlri4(PREFIX));
            after(Duration::from_millis(100)).await;
            assert_eq!(kernel.held(), None);
            kernel.taken.store(false, Ordering::Relaxed);
            after(Duration::from_secs(2)).await;
            assert_eq!(kernel.held(), Some(true));
        }

        #[tokio::test(start_paused = true)]
        async fn a_withdrawn_route_is_no_longer_retried() {
            for null in [false, true] {
                let (fib, kernel) = manager(true);
                if null {
                    fib.apply_blackhole_v4(nlri4(PREFIX));
                } else {
                    announce(&fib);
                }
                after(Duration::from_millis(100)).await;
                if null {
                    fib.withdraw_blackhole_v4(nlri4(PREFIX));
                } else {
                    fib.apply_v4(BestPathChange::Withdrawn(nlri4(PREFIX)));
                }
                after(Duration::from_millis(100)).await;
                kernel.taken.store(false, Ordering::Relaxed);
                let attempts = kernel.attempts();
                after(Duration::from_secs(120)).await;
                assert_eq!(kernel.attempts(), attempts, "null: {null}");
                assert_eq!(kernel.held(), None);
            }
        }
    }

    // ── A removal that fails ──────────────────────────────────────────────────

    /// A writer whose deletes fail while `failing`, leaving its route to be
    /// removed by `cleanup`.
    #[derive(Clone, Default)]
    struct Undeletable {
        failing: Arc<AtomicBool>,
        left: Arc<AtomicBool>,
        cleanups: Arc<Mutex<usize>>,
    }

    impl FibWrite for Undeletable {
        fn unfinished(&self) -> bool {
            self.left.load(Ordering::Relaxed)
        }
        async fn cleanup(&self) -> io::Result<Vec<(IpAddr, u8)>> {
            *self.cleanups.lock().unwrap() += 1;
            if self.failing.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            self.left.store(false, Ordering::Relaxed);
            Ok(vec![("100.64.1.0".parse().unwrap(), 24)])
        }
        async fn install_v4(&self, _: Ipv4Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
            Ok(())
        }
        async fn withdraw_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
            if self.failing.load(Ordering::Relaxed) {
                self.left.store(true, Ordering::Relaxed);
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        }
        async fn install_v6(&self, _: Ipv6Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
            Ok(())
        }
        async fn withdraw_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
            Ok(())
        }
        async fn install_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
            Ok(())
        }
        async fn install_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
            Ok(())
        }
        async fn withdraw_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
            Ok(())
        }
        async fn withdraw_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
            Ok(())
        }
    }

    /// A withdrawn prefix is asked for nothing again, so the writer task has to
    /// return to the route by itself, and readiness follows.
    #[tokio::test(start_paused = true)]
    async fn a_route_that_could_not_be_removed_is_tried_again() {
        let kernel = Undeletable::default();
        let fib = FibManager::new(kernel.clone(), NextHopAsGateway);
        let failures = fib.failures();
        kernel.failing.store(true, Ordering::Relaxed);
        fib.apply_v4(BestPathChange::Withdrawn(nlri4("100.64.1.0/24")));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(*kernel.cleanups.lock().unwrap(), 2, "after 1 s and 3 s");
        assert!(failures.describe().is_some());

        kernel.failing.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(!kernel.unfinished());
        assert_eq!(failures.describe(), None);
        let settled = *kernel.cleanups.lock().unwrap();
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(*kernel.cleanups.lock().unwrap(), settled);
    }

    /// Readiness (`ObservedFibWriter`) counts a prefix until a later call for
    /// it succeeds, so nothing may follow a refused or blocked install.
    #[tokio::test]
    async fn a_failed_install_stays_outstanding() {
        use crate::supervision::fib::{FibFailures, ObservedFibWriter};

        let (mock, _) = MockFibWriter::failing();
        let failures = FibFailures::default();
        let writer = ObservedFibWriter {
            writer: mock,
            failures: failures.clone(),
        };
        let mut v4 = HashMap::new();
        v4.insert("10.0.0.0/8".parse().unwrap(), v4_install("192.0.2.1"));
        process_batch(&writer, v4, HashMap::new()).await;
        assert_eq!(
            failures.describe().as_deref(),
            Some("1 prefixes not applied to the kernel")
        );
    }

    // ── A journal that cannot be written ─────────────────────────────────────

    mod unrecorded {
        use std::{
            io,
            net::{Ipv4Addr, Ipv6Addr},
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Duration,
        };

        use ironbgp_rib::BestPathChange;
        use ironbgp_sys::{FibWrite, fib::Change};

        use super::{
            ApplyFibChange, FibManager, ImmediateNextHop, NextHopAsGateway, nlri4, route4,
        };

        /// A destination and its gateway, or none for a removal.
        type Write = (Ipv4Addr, Option<Ipv4Addr>);

        /// A writer whose record can fail, as the real one reports it: writes
        /// are then refused and change nothing.
        #[derive(Clone, Default)]
        struct Journaled {
            broken: Arc<AtomicBool>,
            /// Every write that reached the kernel.
            written: Arc<Mutex<Vec<Write>>>,
            batches: Arc<Mutex<Vec<usize>>>,
            recoveries: Arc<AtomicUsize>,
        }

        impl Journaled {
            fn check(&self) -> io::Result<()> {
                if self.broken.load(Ordering::Relaxed) {
                    return Err(ironbgp_sys::fib::unrecorded(
                        &io::ErrorKind::StorageFull.into(),
                    ));
                }
                Ok(())
            }

            fn write(&self, dst: Ipv4Addr, via: Option<Ipv4Addr>) -> io::Result<()> {
                self.check()?;
                self.written.lock().unwrap().push((dst, via));
                Ok(())
            }

            fn written(&self) -> Vec<Write> {
                self.written.lock().unwrap().clone()
            }
        }

        impl FibWrite for Journaled {
            fn prepare(&self, changes: &[Change]) -> io::Result<()> {
                self.check()?;
                if !changes.is_empty() {
                    self.batches.lock().unwrap().push(changes.len());
                }
                Ok(())
            }
            fn recover(&self) -> io::Result<()> {
                self.recoveries.fetch_add(1, Ordering::Relaxed);
                self.check()
            }
            async fn install_v4(
                &self,
                dst: Ipv4Addr,
                _: u8,
                next_hop: ImmediateNextHop,
            ) -> io::Result<()> {
                let std::net::IpAddr::V4(gateway) = next_hop.gateway else {
                    panic!("an IPv4 gateway");
                };
                self.write(dst, Some(gateway))
            }
            async fn withdraw_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
                self.write(dst, None)
            }
            async fn install_v6(&self, _: Ipv6Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
                self.check()
            }
            async fn withdraw_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
                self.check()
            }
            async fn install_blackhole_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
                self.write(dst, None)
            }
            async fn withdraw_blackhole_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
                self.write(dst, None)
            }
            async fn install_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
                self.check()
            }
            async fn withdraw_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
                self.check()
            }
        }

        fn announce(fib: &FibManager, prefix: &str, next_hop: &str) {
            fib.apply_v4(BestPathChange::Announced(
                nlri4(prefix),
                route4(prefix, next_hop),
            ));
        }

        async fn after(wait: Duration) {
            tokio::time::sleep(wait).await;
        }

        fn a(address: &str) -> Ipv4Addr {
            address.parse().unwrap()
        }

        /// While nothing can be recorded nothing is written; the latest wanted
        /// state of each prefix is applied once it can be.
        #[tokio::test(start_paused = true)]
        async fn changes_wait_for_the_journal_and_the_latest_is_applied() {
            let kernel = Journaled::default();
            let fib = FibManager::new(kernel.clone(), NextHopAsGateway);
            announce(&fib, "100.64.1.0/24", "192.0.2.1");
            announce(&fib, "100.64.2.0/24", "192.0.2.1");
            after(Duration::from_millis(100)).await;
            assert_eq!(kernel.written().len(), 2);

            kernel.broken.store(true, Ordering::Relaxed);
            announce(&fib, "100.64.1.0/24", "192.0.2.2");
            fib.apply_v4(BestPathChange::Withdrawn(nlri4("100.64.2.0/24")));
            announce(&fib, "100.64.3.0/24", "192.0.2.1");
            after(Duration::from_millis(100)).await;
            announce(&fib, "100.64.1.0/24", "192.0.2.3");
            after(Duration::from_secs(100)).await;
            assert_eq!(kernel.written().len(), 2, "nothing written while broken");
            // 1, 2, 4, 8, 16, 30, 30: backed off, and still trying.
            assert_eq!(kernel.recoveries.load(Ordering::Relaxed), 7);

            kernel.broken.store(false, Ordering::Relaxed);
            after(Duration::from_secs(31)).await;
            let mut applied = kernel.written().split_off(2);
            applied.sort();
            applied.dedup();
            assert_eq!(
                applied,
                [
                    (a("100.64.1.0"), Some(a("192.0.2.3"))),
                    (a("100.64.2.0"), None),
                    (a("100.64.3.0"), Some(a("192.0.2.1"))),
                ]
            );
        }

        /// One record for a batch, not one for each route in it.
        #[tokio::test(start_paused = true)]
        async fn a_batch_is_recorded_once() {
            let kernel = Journaled::default();
            let fib = FibManager::new(kernel.clone(), NextHopAsGateway);
            for n in 0..50 {
                announce(&fib, &format!("100.64.{n}.0/24"), "192.0.2.1");
            }
            after(Duration::from_millis(100)).await;
            assert_eq!(*kernel.batches.lock().unwrap(), [50]);
        }

        /// A record found broken with nothing to write is still noticed.
        #[tokio::test(start_paused = true)]
        async fn an_idle_writer_notices_a_broken_journal_and_recovers() {
            let kernel = Journaled::default();
            let _fib = FibManager::new(kernel.clone(), NextHopAsGateway);
            kernel.broken.store(true, Ordering::Relaxed);
            after(Duration::from_secs(7)).await;
            assert!(kernel.recoveries.load(Ordering::Relaxed) >= 1);
        }
    }

    // ── process_batch unit tests ──────────────────────────────────────────────
    //
    // These call `process_batch` directly, bypassing the tokio scheduler
    // entirely — no yields, no timing, no spawned-task race conditions.
    // Static dispatch: the compiler monomorphises `process_batch<MockFibWriter>`
    // at compile time; no vtable is involved.

    fn v4_install(gw: &str) -> PendingV4 {
        PendingV4::Install {
            next_hop: gw.parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn test_process_batch_install_v4_calls_writer() {
        let (mock, calls) = MockFibWriter::new();
        let gw: Ipv4Addr = "192.0.2.1".parse().unwrap();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, v4_install("192.0.2.1"));
        process_batch(&mock, v4, HashMap::new()).await;
        let c = calls.lock().unwrap();
        assert_eq!(c.installed_v4, vec![(Ipv4Addr::new(10, 0, 0, 0), 8, gw)]);
        assert!(c.withdrawn_v4.is_empty());
    }

    #[tokio::test]
    async fn test_process_batch_withdraw_v4_calls_writer() {
        let (mock, calls) = MockFibWriter::new();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, PendingV4::Withdraw);
        process_batch(&mock, v4, HashMap::new()).await;
        let c = calls.lock().unwrap();
        assert_eq!(c.withdrawn_v4, vec![(Ipv4Addr::new(10, 0, 0, 0), 8)]);
        assert!(c.installed_v4.is_empty());
    }

    #[tokio::test]
    async fn test_process_batch_install_v6_calls_writer() {
        let (mock, calls) = MockFibWriter::new();
        let gw: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(
            nlri,
            PendingV6::Install {
                next_hop: gw.into(),
            },
        );
        process_batch(&mock, HashMap::new(), v6).await;
        let c = calls.lock().unwrap();
        assert_eq!(
            c.installed_v6,
            vec![("2001:db8::".parse().unwrap(), 32, gw)]
        );
        assert!(c.withdrawn_v6.is_empty());
    }

    #[tokio::test]
    async fn test_process_batch_withdraw_v6_calls_writer() {
        let (mock, calls) = MockFibWriter::new();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(nlri, PendingV6::Withdraw);
        process_batch(&mock, HashMap::new(), v6).await;
        let c = calls.lock().unwrap();
        assert_eq!(c.withdrawn_v6, vec![("2001:db8::".parse().unwrap(), 32)]);
        assert!(c.installed_v6.is_empty());
    }

    #[tokio::test]
    async fn test_process_batch_blackhole_v4_calls_install_blackhole() {
        let (mock, calls) = MockFibWriter::new();
        let nlri: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, PendingV4::Blackhole);
        process_batch(&mock, v4, HashMap::new()).await;
        let c = calls.lock().unwrap();
        assert_eq!(
            c.blackhole_v4,
            vec![("192.0.2.0".parse().unwrap(), 24)],
            "Blackhole variant must call install_blackhole_v4"
        );
        assert!(c.installed_v4.is_empty(), "must not call install_v4");
    }

    #[tokio::test]
    async fn test_process_batch_blackhole_v6_calls_install_blackhole() {
        let (mock, calls) = MockFibWriter::new();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(nlri, PendingV6::Blackhole);
        process_batch(&mock, HashMap::new(), v6).await;
        let c = calls.lock().unwrap();
        assert_eq!(
            c.blackhole_v6,
            vec![("2001:db8::".parse().unwrap(), 32)],
            "Blackhole variant must call install_blackhole_v6"
        );
        assert!(c.installed_v6.is_empty(), "must not call install_v6");
    }

    #[tokio::test]
    async fn test_process_batch_withdraw_blackhole_v4_calls_withdraw_blackhole() {
        let (mock, calls) = MockFibWriter::new();
        let nlri: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, PendingV4::WithdrawBlackhole);
        process_batch(&mock, v4, HashMap::new()).await;
        let c = calls.lock().unwrap();
        assert_eq!(
            c.withdrawn_v4,
            vec![("192.0.2.0".parse().unwrap(), 24)],
            "WithdrawBlackhole must call withdraw_blackhole_v4"
        );
        assert!(c.withdrawn_v6.is_empty());
    }

    #[tokio::test]
    async fn test_process_batch_withdraw_blackhole_v6_calls_withdraw_blackhole() {
        let (mock, calls) = MockFibWriter::new();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(nlri, PendingV6::WithdrawBlackhole);
        process_batch(&mock, HashMap::new(), v6).await;
        let c = calls.lock().unwrap();
        assert_eq!(
            c.withdrawn_v6,
            vec![("2001:db8::".parse().unwrap(), 32)],
            "WithdrawBlackhole must call withdraw_blackhole_v6"
        );
        assert!(c.withdrawn_v4.is_empty());
    }

    #[tokio::test]
    async fn test_fib_manager_withdraw_blackhole_v4_queues_withdraw_blackhole_variant() {
        let (mock, _calls) = MockFibWriter::new();
        let mgr = FibManager::new(mock, NextHopAsGateway);
        let nlri: Nlri<Ipv4Addr> = "192.0.3.0/24".parse().unwrap();
        mgr.withdraw_blackhole_v4(nlri);
        let snap = mgr.pending_v4_snapshot();
        assert_eq!(
            snap[&nlri],
            PendingV4::WithdrawBlackhole,
            "withdraw_blackhole_v4 must queue WithdrawBlackhole, not Withdraw"
        );
    }

    #[tokio::test]
    async fn test_process_batch_install_failure_does_not_panic() {
        // A failing writer must log a warning and continue — not panic or abort.
        let (mock, calls) = MockFibWriter::failing();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, v4_install("192.0.2.1"));
        // The withdraw on a different prefix must still succeed after the install fails.
        let nlri2: Nlri<Ipv4Addr> = "172.16.0.0/12".parse().unwrap();
        v4.insert(nlri2, PendingV4::Withdraw);
        process_batch(&mock, v4, HashMap::new()).await;
        let c = calls.lock().unwrap();
        // install_v4 errored (fail_v4=true), withdraw_v4 succeeded.
        assert!(
            c.installed_v4.is_empty(),
            "failed install must not be recorded"
        );
        // Only the Withdraw: a failed install leaves the writer holding nothing
        // (`FibWrite`), so there is nothing to undo, and a withdrawal after it
        // would read as the failure having been settled.
        assert_eq!(c.withdrawn_v4, [(nlri2.prefix().ip(), 12)]);
    }

    #[tokio::test]
    async fn test_process_batch_mixed_v4_and_v6_processed_independently() {
        let (mock, calls) = MockFibWriter::new();
        let nlri4: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let nlri6: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let gw6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri4, PendingV4::Withdraw);
        let mut v6 = HashMap::new();
        v6.insert(
            nlri6,
            PendingV6::Install {
                next_hop: gw6.into(),
            },
        );
        process_batch(&mock, v4, v6).await;
        let c = calls.lock().unwrap();
        assert_eq!(c.withdrawn_v4.len(), 1);
        assert_eq!(c.installed_v6.len(), 1);
        assert!(c.installed_v4.is_empty());
        assert!(c.withdrawn_v6.is_empty());
    }

    // ── Kernel write metrics ─────────────────────────────────────────────────

    fn fib_failure_counter<'a>(
        snap: &'a MetricsSnapshot,
        afi: &str,
        op: &str,
    ) -> Option<&'a DebugValue> {
        snap.get(&(
            "ironbgpd_bgp_fib_write_failures_total".to_string(),
            vec![
                ("afi".to_string(), afi.to_string()),
                ("op".to_string(), op.to_string()),
            ],
        ))
    }

    /// `process_batch` is async, but `capture`'s closure must be synchronous
    /// (`metrics::with_local_recorder` sets a thread-local only for the
    /// duration of a plain `FnOnce`) — so every test below builds a local
    /// current-thread runtime and `block_on`s inside that closure, matching
    /// the pattern already used for async proptest bodies in
    /// `outbound.rs`'s `prop_tests` module.
    fn capture_batch(
        mock: &MockFibWriter,
        v4: HashMap<Nlri<Ipv4Addr>, PendingV4>,
        v6: HashMap<Nlri<Ipv6Addr>, PendingV6>,
    ) -> MetricsSnapshot {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        capture(|| {
            rt.block_on(process_batch(mock, v4, v6));
        })
    }

    #[test]
    fn test_process_batch_install_v4_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, v4_install("192.0.2.1"));
        let snap = capture_batch(&mock, v4, HashMap::new());
        assert_eq!(
            fib_failure_counter(&snap, "ipv4", "install"),
            Some(&DebugValue::Counter(1))
        );
    }

    #[test]
    fn test_process_batch_withdraw_v4_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing_all();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, PendingV4::Withdraw);
        let snap = capture_batch(&mock, v4, HashMap::new());
        assert_eq!(
            fib_failure_counter(&snap, "ipv4", "withdraw"),
            Some(&DebugValue::Counter(1))
        );
    }

    #[test]
    fn test_process_batch_withdraw_v6_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing_v6();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(nlri, PendingV6::Withdraw);
        let snap = capture_batch(&mock, HashMap::new(), v6);
        assert_eq!(
            fib_failure_counter(&snap, "ipv6", "withdraw"),
            Some(&DebugValue::Counter(1))
        );
    }

    #[test]
    fn test_process_batch_blackhole_v4_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing_all();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, PendingV4::Blackhole);
        let snap = capture_batch(&mock, v4, HashMap::new());
        assert_eq!(
            fib_failure_counter(&snap, "ipv4", "blackhole"),
            Some(&DebugValue::Counter(1))
        );
    }

    #[test]
    fn test_process_batch_withdraw_blackhole_v4_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing_all();
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let mut v4 = HashMap::new();
        v4.insert(nlri, PendingV4::WithdrawBlackhole);
        let snap = capture_batch(&mock, v4, HashMap::new());
        assert_eq!(
            fib_failure_counter(&snap, "ipv4", "withdraw_blackhole"),
            Some(&DebugValue::Counter(1))
        );
    }

    #[test]
    fn test_process_batch_blackhole_v6_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing_all();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(nlri, PendingV6::Blackhole);
        let snap = capture_batch(&mock, HashMap::new(), v6);
        assert_eq!(
            fib_failure_counter(&snap, "ipv6", "blackhole"),
            Some(&DebugValue::Counter(1))
        );
    }

    #[test]
    fn test_process_batch_withdraw_blackhole_v6_failure_increments_failure_counter() {
        let (mock, _calls) = MockFibWriter::failing_all();
        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(nlri, PendingV6::WithdrawBlackhole);
        let snap = capture_batch(&mock, HashMap::new(), v6);
        assert_eq!(
            fib_failure_counter(&snap, "ipv6", "withdraw_blackhole"),
            Some(&DebugValue::Counter(1))
        );
    }

    fn nlri4(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    fn nlri6(s: &str) -> Nlri<Ipv6Addr> {
        s.parse().unwrap()
    }

    fn route4(prefix: &str, gateway: &str) -> ironbgp_rib::Route<Ipv4Addr> {
        RouteBuilder::new(nlri4(prefix), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(gateway.parse().unwrap()))
            .build()
    }

    fn route6(prefix: &str, gateway: &str) -> ironbgp_rib::Route<Ipv6Addr> {
        RouteBuilder::new(nlri6(prefix), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6(gateway.parse().unwrap()))
            .build()
    }

    fn route4_no_nh(prefix: &str) -> ironbgp_rib::Route<Ipv4Addr> {
        RouteBuilder::new(nlri4(prefix), Origin::Igp, AsPath::new()).build()
    }

    fn make_fm() -> FibManager {
        FibManager {
            pending_v4: Default::default(),
            pending_v6: Default::default(),
            reresolve: Default::default(),
            notify: Default::default(),
            finish: tokio::sync::mpsc::unbounded_channel().0,
            failures: Default::default(),
        }
    }

    // ── apply_v4 ─────────────────────────────────────────────────────────────

    #[test]
    fn test_apply_v4_announced_records_install() {
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4("10.0.0.0/8", "192.0.2.1"),
        ));
        let snap = fm.pending_v4_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[&nlri4("10.0.0.0/8")],
            PendingV4::Install {
                next_hop: "192.0.2.1".parse().unwrap()
            }
        );
    }

    #[test]
    fn test_apply_v4_withdrawn_records_withdraw() {
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Withdrawn(nlri4("192.168.0.0/24")));
        let snap = fm.pending_v4_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[&nlri4("192.168.0.0/24")], PendingV4::Withdraw);
    }

    #[test]
    fn test_apply_v4_unchanged_records_nothing() {
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Unchanged);
        assert!(fm.pending_v4_snapshot().is_empty());
    }

    #[test]
    fn an_ipv4_route_with_no_next_hop_removes_what_it_displaced() {
        // ADR-109: the kernel holds the selected route where it can be
        // installed, and otherwise none of ours.
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4("10.0.0.0/8", "192.0.2.1"),
        ));
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4_no_nh("10.0.0.0/8"),
        ));
        assert_eq!(
            fm.pending_v4_snapshot(),
            HashMap::from([(nlri4("10.0.0.0/8"), PendingV4::Withdraw)])
        );
    }

    #[test]
    fn test_apply_v4_deduplicates_same_prefix() {
        // A rapid withdraw followed by a re-announce should leave only Install.
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Withdrawn(nlri4("10.0.0.0/8")));
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4("10.0.0.0/8", "192.0.2.1"),
        ));
        let snap = fm.pending_v4_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[&nlri4("10.0.0.0/8")],
            PendingV4::Install {
                next_hop: "192.0.2.1".parse().unwrap()
            },
            "last write wins — Install must overwrite the earlier Withdraw"
        );
    }

    #[test]
    fn test_apply_v4_deduplicates_oscillating_gateway() {
        // Two rapid best-path changes for the same prefix — only the last gateway survives.
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4("10.0.0.0/8", "192.0.2.1"),
        ));
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4("10.0.0.0/8", "192.0.2.2"),
        ));
        let snap = fm.pending_v4_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[&nlri4("10.0.0.0/8")],
            PendingV4::Install {
                next_hop: "192.0.2.2".parse().unwrap()
            },
            "last gateway wins"
        );
    }

    #[test]
    fn test_apply_v4_multiple_prefixes_tracked_independently() {
        let fm = make_fm();
        fm.apply_v4(BestPathChange::Announced(
            nlri4("10.0.0.0/8"),
            route4("10.0.0.0/8", "192.0.2.1"),
        ));
        fm.apply_v4(BestPathChange::Withdrawn(nlri4("172.16.0.0/12")));
        let snap = fm.pending_v4_snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(
            snap[&nlri4("10.0.0.0/8")],
            PendingV4::Install {
                next_hop: "192.0.2.1".parse().unwrap()
            }
        );
        assert_eq!(snap[&nlri4("172.16.0.0/12")], PendingV4::Withdraw);
    }

    // ── apply_v6 ─────────────────────────────────────────────────────────────

    #[test]
    fn test_apply_v6_announced_records_install() {
        let fm = make_fm();
        fm.apply_v6(BestPathChange::Announced(
            nlri6("2001:db8::/32"),
            route6("2001:db8::/32", "2001:db8::1"),
        ));
        let snap = fm.pending_v6_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[&nlri6("2001:db8::/32")],
            PendingV6::Install {
                next_hop: "2001:db8::1".parse::<Ipv6Addr>().unwrap().into()
            }
        );
    }

    #[test]
    fn test_apply_v6_withdrawn_records_withdraw() {
        let fm = make_fm();
        fm.apply_v6(BestPathChange::Withdrawn(nlri6("2001:db8::/32")));
        let snap = fm.pending_v6_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[&nlri6("2001:db8::/32")], PendingV6::Withdraw);
    }

    #[test]
    fn test_apply_v6_unchanged_records_nothing() {
        let fm = make_fm();
        fm.apply_v6(BestPathChange::<Ipv6Addr>::Unchanged);
        assert!(fm.pending_v6_snapshot().is_empty());
    }

    #[test]
    fn test_apply_v6_deduplicates_same_prefix() {
        let fm = make_fm();
        fm.apply_v6(BestPathChange::Withdrawn(nlri6("2001:db8::/32")));
        fm.apply_v6(BestPathChange::Announced(
            nlri6("2001:db8::/32"),
            route6("2001:db8::/32", "2001:db8::1"),
        ));
        let snap = fm.pending_v6_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[&nlri6("2001:db8::/32")],
            PendingV6::Install {
                next_hop: "2001:db8::1".parse::<Ipv6Addr>().unwrap().into()
            },
            "Install must overwrite the earlier Withdraw"
        );
    }

    #[test]
    fn test_apply_v6_with_link_local_uses_global_as_gateway() {
        let fm = make_fm();
        let global: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let link_local: Ipv6Addr = "fe80::1".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6WithLinkLocal { global, link_local })
            .build();
        fm.apply_v6(BestPathChange::Announced(nlri6("2001:db8::/32"), route));
        let snap = fm.pending_v6_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[&nlri6("2001:db8::/32")],
            PendingV6::Install {
                next_hop: Ipv6NextHop {
                    address: global,
                    link_local: Some(link_local),
                }
            },
            "V6WithLinkLocal is resolved from the global address"
        );
    }

    #[test]
    fn an_ipv6_route_with_no_ipv6_next_hop_removes_what_it_displaced() {
        // As for IPv4: with no next hop, or one of the other family.
        let prefix = nlri6("2001:db8::/32");
        let route = || RouteBuilder::new(prefix, Origin::Igp, AsPath::new());
        let v4 = NextHop::V4(Ipv4Addr::new(192, 0, 2, 1));
        for unusable in [route().build(), route().next_hop(v4).build()] {
            let fm = make_fm();
            fm.apply_v6(BestPathChange::Announced(
                prefix,
                route6("2001:db8::/32", "2001:db8:1::1"),
            ));
            fm.apply_v6(BestPathChange::Announced(prefix, unusable));
            assert_eq!(
                fm.pending_v6_snapshot(),
                HashMap::from([(prefix, PendingV6::Withdraw)])
            );
        }
    }

    // ── DaemonOracle ─────────────────────────────────────────────────────────

    #[test]
    fn test_daemon_oracle_empty_snapshot_not_reachable() {
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        assert!(!oracle.is_reachable(&NextHop::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(
            oracle
                .igp_metric(&NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
                .is_none()
        );
    }

    #[test]
    fn test_daemon_oracle_v6_next_hop_not_reachable() {
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        let gw: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert!(!oracle.is_reachable(&NextHop::V6(gw)));
        assert!(oracle.igp_metric(&NextHop::V6(gw)).is_none());
    }

    // ── Self-resolving routes (RFC 4271 §9.1.2, §9.1.2.1) ────────────────────

    /// The default `fib_table` and `fib_metric`.
    const SLOT: super::InstallSlot = super::InstallSlot {
        table: 254,
        metric: 20,
        resolving_table: 254,
    };

    /// "it is also important that implementations do not consider feasible
    /// routes that would become unresolvable if they were installed in the
    /// Routing Table [...] (an example of such routes would be mutually
    /// recursive routes)".
    #[test]
    fn a_route_that_would_become_its_own_resolver_is_recognised() {
        use std::net::IpAddr;

        use ironbgp_sys::fib::{Resolution, ResolvingRoute, TableId};

        let ip = |a: &str| a.parse::<IpAddr>().unwrap();
        let via_gateway = |matched_len, table, priority| Resolution {
            next_hop: ImmediateNextHop::direct(ip("10.0.0.9")),
            matched_len,
            attached: false,
            route: Some(ResolvingRoute {
                table: TableId::new(table).unwrap(),
                priority,
            }),
        };
        let attached = |priority| Resolution {
            attached: true,
            ..via_gateway(24, 254, priority)
        };
        let check = |resolution, destination: &str, len, next_hop: &str| {
            super::captures(SLOT, &resolution, ip(destination), len, ip(next_hop))
        };

        // More specific than the resolving /23 and covering NEXT_HOP.
        let slash23 = via_gateway(23, 254, 0);
        assert!(check(slash23, "198.18.10.0", 24, "198.18.10.10"));
        // Anything covering NEXT_HOP beats a default route.
        let default = via_gateway(0, 254, 0);
        assert!(check(default, "198.18.0.0", 15, "198.18.10.10"));
        assert!(check(
            via_gateway(32, 254, 0),
            "2001:db8::",
            48,
            "2001:db8::1"
        ));
        // Does not cover NEXT_HOP.
        assert!(!check(default, "198.18.11.0", 24, "198.18.10.10"));
        // Less specific than the resolving route: that route keeps resolving.
        let slash24 = via_gateway(24, 254, 100);
        assert!(!check(slash24, "198.18.0.0", 15, "198.18.10.10"));
        // A default route stands behind the one resolving it unless it would be
        // preferred.
        assert!(!check(default, "0.0.0.0", 0, "198.18.10.10"));
        assert!(check(
            via_gateway(0, 254, 100),
            "0.0.0.0",
            0,
            "198.18.10.10"
        ));

        // The same prefix. Equal metric is excluded (the writer's exclusive
        // creation would be refused there; see `captures`); a lower one is
        // preferred over the resolving route; a higher one stands behind it.
        let same = |table, priority| {
            check(
                via_gateway(24, table, priority),
                "198.18.10.0",
                24,
                "198.18.10.10",
            )
        };
        assert!(same(254, 20), "the same slot");
        assert!(same(254, 100), "preferred over it");
        assert!(!same(254, 10), "stands behind it");
        // Another table: neither the same slot nor preferred.
        assert!(!same(100, 20));

        // NEXT_HOP is on an attached subnet: no route is followed to it. Only
        // the subnet route's own slot is excluded, as above.
        assert!(!check(attached(0), "10.0.0.2", 32, "10.0.0.2"));
        assert!(!check(attached(0), "10.0.0.0", 24, "10.0.0.2"));
        assert!(!check(attached(256), "10.0.0.0", 24, "10.0.0.2"));
        assert!(check(attached(20), "10.0.0.0", 24, "10.0.0.2"));
    }

    /// The routing table of §9.1.2 is the one next hops are resolved in. A
    /// route installed elsewhere cannot make its `NEXT_HOP` unresolvable.
    #[test]
    fn only_a_write_into_the_resolving_table_can_take_over_a_next_hop() {
        use std::net::IpAddr;

        use ironbgp_sys::fib::{Resolution, ResolvingRoute, TableId};

        let ip = |a: &str| a.parse::<IpAddr>().unwrap();
        let resolved = |matched_len, table| Resolution {
            next_hop: ImmediateNextHop::direct(ip("10.0.0.9")),
            matched_len,
            attached: false,
            route: Some(ResolvingRoute {
                table: TableId::new(table).unwrap(),
                priority: 20,
            }),
        };
        // (installed into, resolved in, whether the write is seen)
        let tables = [
            (254, 254, true),
            (100, 100, true),
            // Linux writes table 0 into `main`.
            (0, 254, true),
            // Every table is compared, the installed one among them.
            (100, 0, true),
            (100, 254, false),
            (254, 100, false),
            (0, 100, false),
        ];
        // A default route resolves, and a longer prefix of each family.
        let cases = [
            (0, "198.18.10.0", 24, "198.18.10.10"),
            (24, "198.18.10.10", 32, "198.18.10.10"),
            (0, "2001:db8::", 48, "2001:db8::10"),
            (64, "2001:db8::10", 128, "2001:db8::10"),
        ];
        for (table, resolving_table, seen) in tables {
            let slot = super::InstallSlot {
                table,
                metric: 20,
                resolving_table,
            };
            let in_table = if resolving_table == 0 {
                254
            } else {
                resolving_table
            };
            for (matched_len, destination, len, next_hop) in cases {
                assert_eq!(
                    super::captures(
                        slot,
                        &resolved(matched_len, in_table),
                        ip(destination),
                        len,
                        ip(next_hop)
                    ),
                    seen,
                    "{destination}/{len}, installed into {table}, resolved in {resolving_table}"
                );
            }
        }
    }

    /// Linux writes table 0 into `main`, and gives an IPv6 route of metric 0
    /// the metric 1024.
    #[test]
    fn the_install_slot_is_what_the_kernel_makes_of_it() {
        let slot = super::InstallSlot {
            table: 0,
            metric: 0,
            resolving_table: 254,
        };
        assert_eq!(slot.written_table(), 254);
        assert_eq!(slot.written_metric("10.0.0.0".parse().unwrap()), 0);
        assert_eq!(slot.written_metric("2001:db8::".parse().unwrap()), 1024);
    }

    // ── Kernel FIB status logging (issue #59) ────────────────────────────────

    #[test]
    fn fib_status_events_mark_load_degradation_cause_changes_and_recovery() {
        use std::time::{Duration, Instant};

        use ironbgp_sys::{SnapshotHealth, fib::DegradedCause};

        use super::{FibStatusEvent, fib_status_event};

        let t0 = Instant::now();
        let ready = |at: Duration| SnapshotHealth::Ready { since: t0 + at };
        let degraded = |cause, attempts| SnapshotHealth::Degraded {
            since: t0 + Duration::from_secs(1),
            cause,
            attempts,
        };
        let lost = DegradedCause::NotificationsLost;
        let inconsistent = DegradedCause::DumpInconsistent;

        assert_eq!(
            fib_status_event((SnapshotHealth::Starting, 0), (ready(Duration::ZERO), 1)),
            Some(FibStatusEvent::Loaded)
        );
        assert_eq!(
            fib_status_event((ready(Duration::ZERO), 1), (degraded(lost, 0), 1)),
            Some(FibStatusEvent::Degraded {
                cause: lost,
                attempts: 0
            })
        );
        // Another retry for the same reason is not news; a new reason is.
        assert_eq!(
            fib_status_event((degraded(lost, 0), 1), (degraded(lost, 1), 1)),
            None
        );
        assert_eq!(
            fib_status_event((degraded(lost, 1), 1), (degraded(inconsistent, 1), 2)),
            Some(FibStatusEvent::Degraded {
                cause: inconsistent,
                attempts: 1
            })
        );
        assert_eq!(
            fib_status_event(
                (degraded(inconsistent, 2), 2),
                (ready(Duration::from_millis(1500)), 3)
            ),
            Some(FibStatusEvent::Recovered {
                after: Some(Duration::from_millis(500)),
                attempts: 2
            })
        );
        // A whole episode coalesced by the watch channel still shows.
        assert_eq!(
            fib_status_event(
                (ready(Duration::ZERO), 3),
                (ready(Duration::from_secs(9)), 4)
            ),
            Some(FibStatusEvent::Recovered {
                after: None,
                attempts: 0
            })
        );
        assert_eq!(
            fib_status_event((ready(Duration::ZERO), 3), (ready(Duration::ZERO), 3)),
            None
        );
    }

    #[test]
    fn a_long_outage_with_one_cause_is_reported_again_at_powers_of_two() {
        use std::time::{Duration, Instant};

        use ironbgp_sys::{SnapshotHealth, fib::DegradedCause};

        use super::{FibStatusEvent, fib_status_event};

        let since = Instant::now() + Duration::from_secs(1);
        let stalled = DegradedCause::DumpStalled;
        let degraded = |attempts| SnapshotHealth::Degraded {
            since,
            cause: stalled,
            attempts,
        };
        let reminders: Vec<u32> = (0..200)
            .filter_map(|n| fib_status_event((degraded(n), 0), (degraded(n + 1), 0)))
            .map(|event| match event {
                FibStatusEvent::StillDegraded {
                    cause, attempts, ..
                } => {
                    assert_eq!(cause, stalled);
                    attempts
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(reminders, [4, 8, 16, 32, 64, 128]);
        // A coalesced jump across a power of two still reminds once.
        assert!(matches!(
            fib_status_event((degraded(5), 0), (degraded(9), 0)),
            Some(FibStatusEvent::StillDegraded { attempts: 9, .. })
        ));
        assert_eq!(fib_status_event((degraded(9), 0), (degraded(9), 0)), None);
    }

    /// A link going down is routine, and the default log starts at WARN; a
    /// snapshot that stays stale, for whatever reason, is not.
    #[test]
    fn a_routine_reread_of_the_kernel_table_is_not_a_warning() {
        use ironbgp_sys::fib::{DegradedCause, Divergence, FibStatus};
        use tracing::Level;

        use super::{FibStatusEvent, log_fib_event};

        let divergence = Divergence::new(1, ("192.0.2.0".parse().unwrap(), 24));
        let (log, _on) = crate::log_capture::capture_all();
        for (cause, attempts, level) in [
            (DegradedCause::RoutesFlushed, 0, Level::INFO),
            (DegradedCause::DumpInconsistent, 1, Level::INFO),
            (DegradedCause::DumpInconsistent, 4, Level::WARN),
            (DegradedCause::NotificationsLost, 0, Level::WARN),
            (DegradedCause::ConnectionLost, 0, Level::WARN),
            (DegradedCause::Diverged(divergence), 0, Level::WARN),
        ] {
            log_fib_event(
                FibStatusEvent::Degraded { cause, attempts },
                &FibStatus::default(),
            );
            let line = log.lines().pop().unwrap();
            assert_eq!(line.level, level, "{cause:?} after {attempts}");
            if matches!(cause, DegradedCause::Diverged(_)) {
                let line = format!("{line:?}");
                assert!(line.contains("192.0.2.0/24"), "says where to look: {line}");
            }
        }
    }

    /// Issue #313: before the first complete read there is no "last known
    /// state" for a next hop to resolve from.
    #[test]
    fn a_kernel_table_never_read_is_not_logged_as_stale() {
        use ironbgp_sys::fib::{DegradedCause, FibStatus};

        use super::{FibStatusEvent, log_fib_event};

        let (log, _on) = crate::log_capture::capture_all();
        let refused = io::Error::from_raw_os_error(1);
        let cause = DegradedCause::ConnectFailed((&refused).into());
        let event = FibStatusEvent::Degraded { cause, attempts: 0 };
        log_fib_event(event, &FibStatus::default());
        let line = log.lines().pop().unwrap();
        assert!(line.message.contains("has not been read"), "{line:?}");
    }

    /// PR #125 review: the logger must not treat the status it finds on
    /// entry as already reported. The supervisor can publish `Degraded` (or
    /// `Ready`) before the logging task first runs.
    #[tokio::test]
    async fn the_status_present_before_the_logger_runs_is_reported() {
        use std::time::{Duration, Instant};

        use ironbgp_sys::{SnapshotHealth, fib::DegradedCause};
        use tokio::sync::watch;

        use super::{FibStatusEvent, watch_fib_status};

        async fn events_for(
            initial: (SnapshotHealth, u64),
            then: Option<(SnapshotHealth, u64)>,
        ) -> Vec<FibStatusEvent> {
            let (tx, rx) = watch::channel(initial);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            let task = tokio::spawn(watch_fib_status(
                rx,
                |s| *s,
                move |e, _| {
                    sink.lock().unwrap().push(e);
                },
            ));
            tokio::task::yield_now().await;
            if let Some(next) = then {
                tx.send(next).unwrap();
            }
            drop(tx);
            task.await.unwrap();
            Arc::try_unwrap(seen).unwrap().into_inner().unwrap()
        }

        let since = Instant::now();
        let lost = DegradedCause::NotificationsLost;
        let degraded = SnapshotHealth::Degraded {
            since,
            cause: lost,
            attempts: 0,
        };
        let ready = SnapshotHealth::Ready {
            since: since + Duration::from_secs(2),
        };

        assert_eq!(
            events_for((degraded, 0), Some((ready, 1))).await,
            [
                FibStatusEvent::Degraded {
                    cause: lost,
                    attempts: 0
                },
                FibStatusEvent::Recovered {
                    after: Some(Duration::from_secs(2)),
                    attempts: 0
                },
            ]
        );
        assert_eq!(events_for((ready, 1), None).await, [FibStatusEvent::Loaded]);
        assert_eq!(events_for((SnapshotHealth::Starting, 0), None).await, []);
    }

    /// RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as
    /// the next hop." 127.0.0.1 is every Linux host's own (its route is in
    /// table `local`), so this reads the real tables and changes nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_kernels_own_addresses_are_not_resolved_for_the_writer() {
        use ironbgp_sys::KernelFib;

        use super::ResolveImmediate;
        let (kernel, _changes) = KernelFib::new(254);
        let resolver = super::KernelResolver {
            oracle: kernel.oracle(),
            slot: SLOT,
        };
        let mut status = kernel.status();
        tokio::spawn(kernel.spawn());
        status.wait_for(|s| s.health().is_ready()).await.unwrap();
        let own = Ipv4Addr::LOCALHOST;
        assert!(resolver.is_this_host(own.into()));
        assert_eq!(resolver.resolve_v4(own), None);
        // An address this host does not have. A documentation address may be
        // assigned to it (TESTING.md, lesson 24), so ask the kernel: it binds
        // whatever its `local` table covers.
        let foreign = ["192.0.2.1", "198.51.100.1", "203.0.113.1"]
            .into_iter()
            .map(|a| a.parse::<Ipv4Addr>().unwrap())
            .find(|a| {
                std::net::UdpSocket::bind((*a, 0))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::AddrNotAvailable)
            })
            .expect("every candidate address can be bound on this host: add another");
        assert!(!resolver.is_this_host(foreign.into()));
    }

    #[test]
    fn daemon_oracle_reads_health_from_the_kernel_fib() {
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        assert_eq!(oracle.0.health(), ironbgp_sys::SnapshotHealth::Starting);
        assert_eq!(oracle.0.status().resyncs(), 0);
    }

    #[test]
    fn test_daemon_oracle_v6_with_link_local_falls_back_to_link_local() {
        // global=2001:db8::1 is not in the FIB, so we fall back to the
        // link-local. fe80::1 is always on-link → reachable.
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        let nh = NextHop::V6WithLinkLocal {
            global: "2001:db8::1".parse().unwrap(),
            link_local: "fe80::1".parse().unwrap(),
        };
        assert!(oracle.is_reachable(&nh));
    }

    #[test]
    fn test_daemon_oracle_igp_metric_v6_with_link_local_no_metric_when_both_miss() {
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        let nh = NextHop::V6WithLinkLocal {
            global: "2001:db8::1".parse().unwrap(),
            link_local: "2001:db8::2".parse().unwrap(),
        };
        assert!(
            oracle.igp_metric(&nh).is_none(),
            "no route in FIB means no IGP metric for V6WithLinkLocal"
        );
    }

    #[test]
    fn test_daemon_oracle_igp_metric_v6_with_link_local_unspecified_global_checks_link_local() {
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        // global=:: (unspecified) forces the code to skip the global branch
        // and look up the link-local. Neither is in the empty FIB, so None.
        let nh = NextHop::V6WithLinkLocal {
            global: Ipv6Addr::UNSPECIFIED,
            link_local: "fe80::1".parse().unwrap(),
        };
        assert!(oracle.igp_metric(&nh).is_none());
    }

    #[test]
    fn test_daemon_oracle_v6_with_link_local_unreachable_when_both_miss() {
        // When neither global nor link-local is reachable, the route is rejected.
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        // link_local here is not actually in fe80::/10, so is_link_local_v6 → false.
        let nh = NextHop::V6WithLinkLocal {
            global: "2001:db8::1".parse().unwrap(),
            link_local: "2001:db8::2".parse().unwrap(),
        };
        assert!(!oracle.is_reachable(&nh));
    }

    #[test]
    fn test_daemon_oracle_v6_with_link_local_global_reachable_returns_true() {
        // global = fe80::1 is link-local → is_v6_reachable returns true immediately,
        // so the "prefer global" branch (line 59) is taken and true is returned
        // without consulting the link-local.
        use ironbgp_rib::oracle::NextHopOracle;
        use ironbgp_sys::KernelFib;
        let (kfib, _rx) = KernelFib::new(254);
        let oracle = super::DaemonOracle(kfib.oracle(), Some(SLOT));
        let nh = NextHop::V6WithLinkLocal {
            global: "fe80::1".parse().unwrap(),
            link_local: "fe80::2".parse().unwrap(),
        };
        assert!(oracle.is_reachable(&nh));
    }

    #[tokio::test]
    async fn test_fib_manager_new_spawns_writer_and_processes_batch() {
        // FibManager::new() is never called in the other tests (they use make_fm()
        // to bypass the tokio::spawn). This test exercises the real constructor and
        // the spawned writer loop by applying a change and waiting for it to drain.
        let (mock, calls) = MockFibWriter::new();
        let fm = FibManager::new(mock, NextHopAsGateway);
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        fm.apply_v4(BestPathChange::Withdrawn(nlri));
        // Give the spawned writer task one scheduler tick to wake and drain.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            calls.lock().unwrap().withdrawn_v4,
            vec![(Ipv4Addr::new(10, 0, 0, 0), 8)]
        );
    }

    #[tokio::test]
    async fn test_process_batch_v6_install_failure_logs_and_continues() {
        // The v6 install/withdraw error arms (tracing::warn inside process_batch)
        // are reached when the writer returns Err for install_v6/withdraw_v6.
        let (mock, calls) = MockFibWriter::failing_v6();
        let gw: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let nlri6: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let nlri6b: Nlri<Ipv6Addr> = "2001:db8:1::/48".parse().unwrap();
        let mut v6 = HashMap::new();
        v6.insert(
            nlri6,
            PendingV6::Install {
                next_hop: gw.into(),
            },
        );
        v6.insert(nlri6b, PendingV6::Withdraw);
        process_batch(&mock, HashMap::new(), v6).await;
        let c = calls.lock().unwrap();
        assert!(
            c.installed_v6.is_empty(),
            "failed install_v6 must not be recorded"
        );
        assert!(
            c.withdrawn_v6.is_empty(),
            "failed withdraw_v6 must not be recorded"
        );
    }

    // ── Finishing at shutdown (issue #233) ───────────────────────────────────

    mod finishing {
        use std::{
            collections::BTreeMap,
            io,
            net::{IpAddr, Ipv4Addr, Ipv6Addr},
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            },
        };

        use ironbgp_rib::BestPathChange;
        use ironbgp_sys::{
            FibWrite,
            fib::{Change, unrecorded},
        };

        use super::{
            ApplyFibChange, FibManager, ImmediateNextHop, NextHopAsGateway, nlri4, nlri6, route4,
            route6,
        };
        use crate::shutdown::{ShutdownMode, coordinator::KernelOutcome};

        /// A kernel that keeps a table and, as the real writer does, says what
        /// it holds.
        #[derive(Clone, Default)]
        struct Kernel {
            table: Arc<Mutex<BTreeMap<(IpAddr, u8), &'static str>>>,
            /// Removals of these fail.
            stuck: Arc<Mutex<Vec<IpAddr>>>,
            /// Every install fails.
            refusing: Arc<AtomicBool>,
            /// Nothing can be recorded: the route journal cannot be written.
            unrecordable: Arc<AtomicBool>,
            /// Another source's route holds these: installs of them fail with
            /// `AlreadyExists`, as the netlink writer reports an ownership
            /// collision.
            taken: Arc<Mutex<Vec<IpAddr>>>,
            /// Every install tried of a taken prefix.
            blocked_attempts: Arc<Mutex<Vec<IpAddr>>>,
        }

        impl Kernel {
            fn set(&self, dst: impl Into<IpAddr>, len: u8, what: Option<&'static str>) {
                let mut table = self.table.lock().unwrap();
                match what {
                    Some(what) => table.insert((dst.into(), len), what),
                    None => table.remove(&(dst.into(), len)),
                };
            }

            fn routes(&self) -> Vec<((IpAddr, u8), &'static str)> {
                self.table.lock().unwrap().clone().into_iter().collect()
            }

            fn recordable(&self) -> io::Result<()> {
                if self.unrecordable.load(Ordering::SeqCst) {
                    return Err(unrecorded(&io::Error::other("journal unwritable")));
                }
                Ok(())
            }

            fn add(&self, dst: impl Into<IpAddr>, len: u8, what: &'static str) -> io::Result<()> {
                self.recordable()?;
                if self.refusing.load(Ordering::SeqCst) {
                    return Err(io::Error::other("refused"));
                }
                let dst = dst.into();
                if self.taken.lock().unwrap().contains(&dst) {
                    self.blocked_attempts.lock().unwrap().push(dst);
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                self.set(dst, len, Some(what));
                Ok(())
            }

            fn remove(&self, dst: IpAddr, len: u8) -> io::Result<()> {
                self.recordable()?;
                if self.stuck.lock().unwrap().contains(&dst) {
                    return Err(io::Error::other("stuck"));
                }
                self.set(dst, len, None);
                Ok(())
            }
        }

        impl FibWrite for Kernel {
            fn prepare(&self, _: &[Change]) -> io::Result<()> {
                self.recordable()
            }
            fn recover(&self) -> io::Result<()> {
                self.recordable()
            }
            fn held_prefixes(&self) -> Vec<(IpAddr, u8)> {
                self.table.lock().unwrap().keys().copied().collect()
            }
            async fn install_v4(&self, d: Ipv4Addr, l: u8, _: ImmediateNextHop) -> io::Result<()> {
                self.add(d, l, "unicast")
            }
            async fn withdraw_v4(&self, d: Ipv4Addr, l: u8) -> io::Result<()> {
                self.remove(d.into(), l)
            }
            async fn install_v6(&self, d: Ipv6Addr, l: u8, _: ImmediateNextHop) -> io::Result<()> {
                self.add(d, l, "unicast")
            }
            async fn withdraw_v6(&self, d: Ipv6Addr, l: u8) -> io::Result<()> {
                self.remove(d.into(), l)
            }
            async fn install_blackhole_v4(&self, d: Ipv4Addr, l: u8) -> io::Result<()> {
                self.add(d, l, "null")
            }
            async fn withdraw_blackhole_v4(&self, d: Ipv4Addr, l: u8) -> io::Result<()> {
                self.remove(d.into(), l)
            }
            async fn install_blackhole_v6(&self, d: Ipv6Addr, l: u8) -> io::Result<()> {
                self.add(d, l, "null")
            }
            async fn withdraw_blackhole_v6(&self, d: Ipv6Addr, l: u8) -> io::Result<()> {
                self.remove(d.into(), l)
            }
        }

        /// Lets the writer task apply everything queued.
        async fn settle(fib: &FibManager) {
            tokio::task::yield_now().await;
            while !(fib.pending_v4_snapshot().is_empty() && fib.pending_v6_snapshot().is_empty()) {
                tokio::task::yield_now().await;
            }
        }

        /// Two unicast routes, one per family, and a null route.
        async fn with_routes() -> (FibManager, Kernel) {
            let kernel = Kernel::default();
            let fib = FibManager::new(kernel.clone(), NextHopAsGateway);
            fib.apply_v4(BestPathChange::Announced(
                nlri4("10.1.0.0/16"),
                route4("10.1.0.0/16", "192.0.2.1"),
            ));
            fib.apply_v6(BestPathChange::Announced(
                nlri6("2001:db8:1::/48"),
                route6("2001:db8:1::/48", "fd00::1"),
            ));
            fib.apply_blackhole_v4(nlri4("10.2.0.0/16"));
            settle(&fib).await;
            assert_eq!(kernel.routes().len(), 3);
            (fib, kernel)
        }

        /// A route the writer holds that was never in its book is removed too:
        /// the null route is not tracked there.
        #[tokio::test]
        async fn withdraw_removes_every_route_it_holds_null_routes_included() {
            let (fib, kernel) = with_routes().await;
            let outcome = fib.finish(ShutdownMode::Withdraw).await;
            assert_eq!(
                outcome,
                KernelOutcome::Withdrawn {
                    removed: 3,
                    failed: 0
                }
            );
            assert!(kernel.routes().is_empty(), "{:?}", kernel.routes());
        }

        /// What was asked for and not yet applied is dropped, not installed
        /// only to be removed.
        #[tokio::test]
        async fn withdraw_drops_what_is_still_pending() {
            let (fib, kernel) = with_routes().await;
            fib.apply_v4(BestPathChange::Announced(
                nlri4("10.3.0.0/16"),
                route4("10.3.0.0/16", "192.0.2.1"),
            ));
            let outcome = fib.finish(ShutdownMode::Withdraw).await;
            assert!(matches!(
                outcome,
                KernelOutcome::Withdrawn { failed: 0, .. }
            ));
            assert!(kernel.routes().is_empty(), "{:?}", kernel.routes());
        }

        /// Routes that will not go are counted, and the rest still go.
        #[tokio::test]
        async fn withdraw_counts_what_could_not_be_removed() {
            let (fib, kernel) = with_routes().await;
            kernel
                .stuck
                .lock()
                .unwrap()
                .push("10.1.0.0".parse().unwrap());
            let outcome = fib.finish(ShutdownMode::Withdraw).await;
            assert_eq!(
                outcome,
                KernelOutcome::Withdrawn {
                    removed: 2,
                    failed: 1
                }
            );
            assert_eq!(kernel.routes().len(), 1);
        }

        /// Retaining keeps every route, and first applies what is pending, so
        /// the kernel holds what the Loc-RIB last chose.
        #[tokio::test]
        async fn retain_keeps_the_routes_and_applies_what_is_pending() {
            let (fib, kernel) = with_routes().await;
            fib.apply_v4(BestPathChange::Announced(
                nlri4("10.3.0.0/16"),
                route4("10.3.0.0/16", "192.0.2.1"),
            ));
            fib.apply_v4(BestPathChange::Withdrawn(nlri4("10.1.0.0/16")));
            let outcome = fib.finish(ShutdownMode::Retain).await;
            assert_eq!(
                outcome,
                KernelOutcome::Retained {
                    routes: 3,
                    unapplied: 0
                }
            );
            let held: Vec<IpAddr> = kernel.routes().iter().map(|((d, _), _)| *d).collect();
            assert!(held.contains(&"10.3.0.0".parse::<IpAddr>().unwrap()));
            assert!(!held.contains(&"10.1.0.0".parse::<IpAddr>().unwrap()));
        }

        /// After either, nothing more is written.
        #[tokio::test]
        async fn nothing_is_written_after_finishing() {
            for mode in [ShutdownMode::Retain, ShutdownMode::Withdraw] {
                let (fib, kernel) = with_routes().await;
                fib.finish(mode).await;
                let before = kernel.routes();
                fib.apply_v4(BestPathChange::Announced(
                    nlri4("10.9.0.0/16"),
                    route4("10.9.0.0/16", "192.0.2.1"),
                ));
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(kernel.routes(), before, "{mode}");
                // A second request finds the task gone and says nothing was
                // done, rather than waiting for ever.
                let again =
                    tokio::time::timeout(std::time::Duration::from_secs(5), fib.finish(mode))
                        .await
                        .expect("finish waited on a task that has ended");
                // What was asked after the first is counted as not applied.
                assert!(matches!(
                    again,
                    KernelOutcome::Retained {
                        routes: 0,
                        unapplied: 1
                    } | KernelOutcome::Withdrawn {
                        removed: 0,
                        failed: 0
                    }
                ));
            }
        }

        /// The production path: `FibManager::spawn` writes through the same
        /// `ObservedFibWriter` the daemon uses, which must not hide what the
        /// writer holds (PR #349 review). The null route is in no book but the
        /// writer's, so only `held_prefixes` through the wrapper finds it.
        #[tokio::test]
        async fn withdraw_through_the_observed_writer_removes_the_null_route() {
            let (fib, kernel) = with_routes().await;
            assert!(
                kernel
                    .routes()
                    .contains(&(("10.2.0.0".parse().unwrap(), 16), "null"))
            );
            fib.finish(ShutdownMode::Withdraw).await;
            assert!(
                !kernel
                    .routes()
                    .iter()
                    .any(|((d, _), _)| *d == "10.2.0.0".parse::<IpAddr>().unwrap()),
                "the null route was left in the kernel: {:?}",
                kernel.routes()
            );
        }

        /// A write that fails while retaining leaves forwarding that is not
        /// what the Loc-RIB chose, and is counted.
        #[tokio::test]
        async fn retain_counts_a_route_whose_install_failed() {
            let (fib, kernel) = with_routes().await;
            kernel.refusing.store(true, Ordering::SeqCst);
            fib.apply_v4(BestPathChange::Announced(
                nlri4("10.3.0.0/16"),
                route4("10.3.0.0/16", "192.0.2.1"),
            ));
            let outcome = fib.finish(ShutdownMode::Retain).await;
            assert!(
                matches!(outcome, KernelOutcome::Retained { unapplied: 1, .. }),
                "{outcome:?}"
            );
            assert_eq!(kernel.routes().len(), 3, "{:?}", kernel.routes());
        }

        /// A withdrawal that fails leaves an obsolete route installed through
        /// the restart, and is counted.
        #[tokio::test]
        async fn retain_counts_a_route_whose_withdrawal_failed() {
            let (fib, kernel) = with_routes().await;
            kernel
                .stuck
                .lock()
                .unwrap()
                .push("10.1.0.0".parse().unwrap());
            fib.apply_v4(BestPathChange::Withdrawn(nlri4("10.1.0.0/16")));
            let outcome = fib.finish(ShutdownMode::Retain).await;
            assert!(
                matches!(outcome, KernelOutcome::Retained { unapplied: 1, .. }),
                "{outcome:?}"
            );
            assert!(
                kernel
                    .routes()
                    .iter()
                    .any(|((d, _), _)| *d == "10.1.0.0".parse::<IpAddr>().unwrap())
            );
        }

        /// With the journal unwritable nothing is written: what is pending is
        /// counted, and the kernel keeps what the journal names.
        #[tokio::test]
        async fn retain_counts_what_a_frozen_journal_kept_from_the_kernel() {
            let (fib, kernel) = with_routes().await;
            let before = kernel.routes();
            kernel.unrecordable.store(true, Ordering::SeqCst);
            fib.apply_v4(BestPathChange::Withdrawn(nlri4("10.1.0.0/16")));
            fib.apply_v6(BestPathChange::Announced(
                nlri6("2001:db8:2::/48"),
                route6("2001:db8:2::/48", "fd00::1"),
            ));
            let outcome = fib.finish(ShutdownMode::Retain).await;
            assert!(
                matches!(outcome, KernelOutcome::Retained { unapplied: 2, .. }),
                "{outcome:?}"
            );
            assert_eq!(kernel.routes(), before);
        }

        /// A route blocked by another source's route for the same prefix, and
        /// still blocked when `finish` tries it one last time, is not as the
        /// Loc-RIB chose: retaining is incomplete (ADR-017; PR #349 re-review
        /// decision 1). RFC 4271 §3.2 leaves FIB installation to local policy,
        /// so this is the daemon's own contract, not an RFC requirement. The
        /// foreign route is left where it is.
        #[tokio::test]
        async fn retain_counts_a_route_still_blocked_after_the_final_retry() {
            for null in [false, true] {
                let (fib, kernel) = with_routes().await;
                let prefix: IpAddr = "10.3.0.0".parse().unwrap();
                kernel.taken.lock().unwrap().push(prefix);
                if null {
                    fib.apply_blackhole_v4(nlri4("10.3.0.0/16"));
                } else {
                    fib.apply_v4(BestPathChange::Announced(
                        nlri4("10.3.0.0/16"),
                        route4("10.3.0.0/16", "192.0.2.1"),
                    ));
                }
                settle(&fib).await;
                let before = kernel.blocked_attempts.lock().unwrap().len();
                assert!(before >= 1, "null: {null}");

                let outcome = fib.finish(ShutdownMode::Retain).await;

                assert!(
                    kernel.blocked_attempts.lock().unwrap().len() > before,
                    "finish did not try the blocked route again (null: {null})"
                );
                assert!(
                    matches!(outcome, KernelOutcome::Retained { unapplied: 1, .. }),
                    "{outcome:?} (null: {null})"
                );
                let report = crate::shutdown::coordinator::Report {
                    mode: ShutdownMode::Retain,
                    sessions: Some(crate::shutdown::coordinator::Closed::default()),
                    kernel: Some(outcome),
                    elapsed: std::time::Duration::ZERO,
                };
                assert!(!report.complete(), "null: {null}");
                assert!(
                    !kernel.routes().iter().any(|((d, _), _)| *d == prefix),
                    "null: {null}"
                );
            }
        }

        /// The other side of the same final retry: a route whose prefix was
        /// freed before shutdown is installed then, and nothing is unapplied.
        #[tokio::test]
        async fn retain_installs_a_blocked_route_freed_before_the_final_retry() {
            let (fib, kernel) = with_routes().await;
            let prefix: IpAddr = "10.3.0.0".parse().unwrap();
            kernel.taken.lock().unwrap().push(prefix);
            fib.apply_v4(BestPathChange::Announced(
                nlri4("10.3.0.0/16"),
                route4("10.3.0.0/16", "192.0.2.1"),
            ));
            settle(&fib).await;
            kernel.taken.lock().unwrap().clear();

            let outcome = fib.finish(ShutdownMode::Retain).await;

            assert_eq!(
                outcome,
                KernelOutcome::Retained {
                    routes: 4,
                    unapplied: 0
                }
            );
            assert!(kernel.routes().iter().any(|((d, _), _)| *d == prefix));
        }

        /// Nothing failed: retaining is complete.
        #[tokio::test]
        async fn retain_with_every_change_applied_counts_none() {
            let (fib, _kernel) = with_routes().await;
            let outcome = fib.finish(ShutdownMode::Retain).await;
            assert!(
                matches!(outcome, KernelOutcome::Retained { unapplied: 0, .. }),
                "{outcome:?}"
            );
        }
    }
}
