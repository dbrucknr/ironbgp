//! Keeps the [`FibSnapshot`] in step with the kernel across notification
//! loss, connection loss and inconsistent dumps.
//!
//! This is the platform-independent half of the snapshot's life cycle. It
//! talks to the kernel only through the [`RouteSource`] / [`RouteFeed`] port;
//! the Linux netlink adapter lives in `linux.rs`, and the tests drive the same
//! code with a scripted fake (`supervisor/tests.rs`).
//!
//! # What can go wrong, and how each is detected
//!
//! The governing texts are netlink(7), the kernel's netlink and route-dump
//! code, and the pinned `netlink-proto` 0.12 crate.
//!
//! - **Dropped notifications.** netlink(7): "The kernel can't send a netlink
//!   message if the socket buffer is full: the message will be dropped [...]
//!   It is up to the application to detect when this happens (via the
//!   `ENOBUFS` error returned by recvmsg(2)) and resynchronize." In
//!   `netlink-proto` 0.12 (`framed.rs`) an `ENOBUFS` from the socket becomes a
//!   synthetic `NLMSG_OVERRUN` message with sequence number 0, which no request
//!   uses, so it reaches the multicast channel; the adapter reports it as
//!   [`Notification::Overrun`]. The kernel reports this once per congestion
//!   episode (`net/netlink/af_netlink.c`): `netlink_overrun` sets `ENOBUFS`
//!   only when it sets `NETLINK_S_CONGESTED`, `netlink_broadcast_deliver` then
//!   drops *every* notification while that bit is set, and `netlink_rcv_wake`
//!   clears it only when a read leaves the queue empty. `sock_error` is
//!   checked before the queue (`__skb_try_recv_datagram`), so the `ENOBUFS`
//!   arrives ahead of anything already queued.
//! - **Unnotified flushes.** The kernel removes IPv4 routes without
//!   `RTM_DELROUTE` when a link goes down, an interface loses its last address
//!   or a nexthop object is deleted. The adapter reports the messages that
//!   imply it as [`Notification::Flushed`] (see `flush.rs`). Which routes went
//!   is not said, so the table is dumped again.
//! - **Connection loss.** Any other receive error or a send error makes
//!   `netlink-proto`'s `Connection` future finish, which drops the sender of the multicast channel: the feed ends
//!   ([`RouteFeed::next`] returns `None`).
//! - **A dump cut short.** A request's response channel is also closed when
//!   the connection finishes, so a dump that loses its connection simply stops.
//!   The adapter therefore treats a dump as complete only when its
//!   `NLMSG_DONE` arrives ([`DumpError::ConnectionLost`] otherwise).
//! - **A dump that misses routes.** The kernel marks a dump
//!   `NLM_F_DUMP_INTR` ("Dump was inconsistent due to sequence change",
//!   `include/uapi/linux/netlink.h`) only for dumpers that record a generation
//!   number via `nl_dump_check_consistent`. The IPv4 and IPv6 route dumpers
//!   (`inet_dump_fib`, `inet6_dump_fib`) do not, so route dumps never carry
//!   the flag. Yet they can skip routes when the table changes between two
//!   dump chunks: `fib6_dump_table` restarts from the root "if the tree
//!   changed" and skips as many routes as it had already sent, which drops an
//!   unchanged route when an earlier one was deleted; `fib_table_dump`
//!   resumes by key and alias index, with the same hazard inside one leaf.
//!   Any such change also sends a notification for that family to our socket,
//!   which is subscribed before the dump starts. So a dump of family F counts
//!   as inconsistent if it carries `NLM_F_DUMP_INTR` **or** any F
//!   notification arrives while it runs, and it is repeated.
//!   (`iproute2`'s `rtnl_dump_filter_l` only prints "Dump was interrupted and
//!   may be inconsistent."; a daemon has to do better.)
//! - **A dump that stops.** `netlink_dump` returns `-ENOBUFS` when it cannot
//!   allocate or charge the next chunk, leaving the dump running
//!   (`cb_running` stays set); `netlink_recvmsg` reports that through
//!   `sk_err`, which `netlink-proto` turns into the same overrun message, and
//!   retries the dump only after it has *received* a queued message. On a
//!   socket with nothing else queued the dump never resumes. So the
//!   supervisor reads notifications while a dump runs, treats an overrun
//!   then as fatal for the dump, and also gives each dump a deadline
//!   ([`DumpTimeout`]). An abandoned dump is still running in the kernel, and
//!   `__netlink_dump_start` answers a new dump on that socket with `EBUSY`,
//!   so abandoning one always replaces the connection.
//!
//! # Recovery
//!
//! After any of these the health becomes [`SnapshotHealth::Degraded`] and the
//! supervisor resynchronizes with [`ResyncBackoff`] delays:
//!
//! 1. Notifications already received are applied to the live snapshot. They
//!    were read before the dump requests are sent, so the dumps will reflect
//!    them too.
//! 2. Each family is dumped into a fresh snapshot, IPv4 then IPv6, while
//!    notifications keep being read. Those that arrive during a family's dump
//!    are applied to the fresh snapshot once that dump completes (replaying a change the dump
//!    already shows is harmless: see `apply_new`). Notifications for a family
//!    not dumped yet are left out of the fresh snapshot, since its dump will
//!    show them. Every notification is also applied to the live snapshot, in
//!    case this attempt is abandoned.
//! 3. An overrun at any point abandons the attempt and nothing is installed:
//!    changes made while the socket was congested were dropped without a
//!    trace, and while a dump runs `netlink_recvmsg` queues the next dump
//!    chunk before `netlink_rcv_wake` looks at the queue, so the episode can
//!    last through the rest of the dump. The next attempt starts after a
//!    delay during which the queue is read to the end, which ends the
//!    episode, so that attempt's dumps are covered by fresh notifications.
//!    If the overrun (or the deadline) catches a dump still running, the
//!    connection is replaced as well.
//! 4. Otherwise the fresh snapshot replaces the old one in a single move under
//!    the write lock; the old one is freed after the lock is released, so
//!    lookups are never blocked for longer than that move.
//!    A flush reported while a dump runs, or after it, may have removed routes
//!    the dump lists, so it makes the attempt inconsistent.
//! 5. If the dumps were consistent the health becomes
//!    [`Ready`](SnapshotHealth::Ready); otherwise it stays degraded and the
//!    supervisor tries again after the next delay. An inconsistent snapshot is
//!    still installed: it is newer than the one it replaces, and every
//!    notification since its dump has been applied.
//!
//! An overrun with no dump running keeps the same connection:
//! `netlink-proto` notes that after `ENOBUFS` "contents of the socket's
//! internal buffer is still valid". A connection loss, a failed dump or an
//! abandoned dump drops the connection (its task is aborted with it) and opens
//! a new one.
//!
//! Between attempts the supervisor keeps applying the notifications it does
//! receive, so a degraded snapshot drifts no further than necessary, and
//! further overruns fold into the pending resynchronization instead of
//! triggering one dump each.
//!
//! # Checking a snapshot nobody has called stale
//!
//! Some divergences give no sign at all (ADR-114 has the evidence):
//!
//! - **Notifications out of order.** Since Linux 6.16 IPv6 routes are added
//!   and deleted without the RTNL mutex, and `ip6_route_multipath_add` and
//!   `__ip6_del_rt_siblings` notify a multipath route only after they release
//!   the table's lock. When one process adds the route just after another
//!   deletes it, `RTM_NEWROUTE` can arrive before `RTM_DELROUTE`, and the
//!   snapshot loses a route the kernel has.
//! - **Messages `netlink-proto` drops**: one it cannot decode, which it only
//!   logs, or one whose sequence number, chosen by the process that made the
//!   change, is that of a request of ours still open.
//! - **Changes the kernel does not notify**, such as those to the nexthop
//!   object behind a route with `net.ipv4.nexthop_compat_mode` off.
//!
//! So while the snapshot is ready, [`follow`] dumps one family at a time,
//! every [`CheckInterval`], and compares the routes lookups use
//! (`RouteMirror::differing`). Agreement needs nothing more. A difference can
//! also come from a change made around the dump, so it counts only if
//!
//! - no notification of that family arrived during the dump, since a dump
//!   can then skip routes (see above); and
//! - a second dump, [`CONFIRM_DELAY`] later, also differs, with no change to
//!   the snapshot in between. A dump can show a change whose notification has
//!   yet to be sent. By then it has been: the kernel sends it right after the
//!   change, and an IPv4 dump first waits for the RTNL mutex, which the
//!   change holds until it is notified.
//!
//! Then the cause is [`DegradedCause::Diverged`] and the snapshot is
//! resynchronized like after a loss. A table that changes during every dump,
//! or between the two each time, is only ever found to agree; the count of
//! inconclusive checks shows it.
//!
//! The dump shares the socket, so that it is ordered with the notifications.
//! An overrun or a stall during a check therefore costs what it does during a
//! resynchronization. A dump the kernel refuses costs nothing: it has ended,
//! and no notification was missed.
//!
//! # Re-reading IPv6 sibling sets
//!
//! An IPv6 ECMP sibling's protocol is reported only when a message describes
//! that sibling, and a dump describes a set only through its first sibling
//! (`fib6_dump_node` in `net/ipv6/ip6_fib.c`: "no need to dump the sibling
//! routes again"). The other siblings carry an inferred protocol (see the
//! `route` module docs).
//!
//! A delete changes what the kernel describes: once the first sibling is gone
//! the next one heads the set, and a lone remaining route is described in
//! full. So while the supervisor follows notifications, a delete that leaves
//! a set headed by a route whose protocol is inferred has that set read back
//! ([`RouteFeed::reread`]) and applied with `RouteMirror::redescribe`.
//! Notifications already received (up to [`REREAD_BATCH`]) are applied
//! first, so a burst of deletes costs one read per table and device, and
//! each change is still signalled at once. An overrun or a connection loss
//! met on the way drops the pending reads: the resynchronization that
//! follows dumps every set afresh.
//!
//! A read that fails or outlasts the [`DumpTimeout`] is dropped, and its sets
//! keep their inferred protocols until a later delete re-reads them. So does
//! a delete applied during a resynchronization: the waits between attempts
//! end in a fresh dump, but a delete notified while the IPv6 dump runs is
//! replayed onto a dump that may predate it.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io, mem,
    num::NonZeroU32,
    sync::{Arc, RwLock},
    time::Duration,
};

use tokio::{
    sync::watch,
    task::coop,
    time::{self, Instant},
};

use super::{
    FibSnapshot, KernelRouteV6, NextHopV6, RouteSlotV6, TableId,
    health::{
        CheckInterval, DegradedCause, Divergence, DumpTimeout, FibStatus, IoFailure, ResyncBackoff,
        SnapshotChecks, SnapshotHealth,
    },
};

// ── Port ──────────────────────────────────────────────────────────────────────

/// An address family the snapshot mirrors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    V4,
    V6,
}

/// One route notification, decoded far enough to be applied to a snapshot.
pub(crate) trait RouteUpdate: Send + 'static {
    /// The family whose table changed. Counts for dump consistency even when
    /// [`apply`](Self::apply) changes nothing (a route in another table or one
    /// installed by BGP still means the kernel's table moved under the dump).
    fn family(&self) -> Family;

    /// Applies the change; returns `true` if the snapshot changed.
    fn apply(&self, snapshot: &mut FibSnapshot) -> bool;

    /// The slot of the IPv6 route this notification deletes, if it deletes
    /// one in the tracked table. Its set may need re-reading (see the module
    /// docs).
    fn deleted_v6(&self) -> Option<RouteSlotV6>;
}

/// What a feed delivers.
#[derive(Debug, Clone)]
pub(crate) enum Notification<U> {
    /// A route was added, replaced or deleted.
    Route(U),
    /// The kernel dropped notifications for this socket (`ENOBUFS`).
    Overrun,
    /// The kernel removes, or has just removed, IPv4 routes without notifying
    /// them.
    Flushed,
}

/// The result of polling a feed without waiting.
#[derive(Debug)]
pub(crate) enum Received<U> {
    Notification(Notification<U>),
    /// Nothing has been received yet.
    Empty,
    /// The connection has ended and everything it received has been read.
    Closed,
}

/// Which routes a dump keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Every route, to become the snapshot.
    All,
    /// Those a lookup or the list of own addresses can depend on, to compare
    /// with the snapshot. The rest can be a full BGP table.
    Used,
}

/// A complete dump of one family.
#[derive(Debug, Default)]
pub(crate) struct DumpReport {
    /// The family's routes asked for, in kernel order (the other family is
    /// empty).
    pub(crate) routes: FibSnapshot,
    /// The kernel set `NLM_F_DUMP_INTR` on one of the dump's messages.
    pub(crate) interrupted: bool,
}

/// Which routes a re-read dump lists: one routing table, and only the routes
/// using a device if one is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RereadFilter {
    pub(crate) table: TableId,
    pub(crate) oif: Option<NonZeroU32>,
}

/// Why a dump did not complete.
#[derive(Debug)]
pub(crate) enum DumpError {
    /// The kernel answered with an error.
    Failed(io::Error),
    /// The connection ended before the dump's `NLMSG_DONE`.
    ConnectionLost,
}

/// One live connection: a stream of route notifications plus the ability to
/// dump the kernel's routes over the same socket, so that notifications and
/// dump replies are ordered with respect to each other.
pub(crate) trait RouteFeed: Send {
    type Update: RouteUpdate;

    /// The next notification, or `None` once the connection has ended.
    ///
    /// Must be cancel safe: the supervisor races it against a timer.
    fn next(&mut self) -> impl Future<Output = Option<Notification<Self::Update>>> + Send;

    /// A notification that has already been received, without waiting.
    fn try_next(&mut self) -> Received<Self::Update>;

    /// Requests a dump of the routes of `family`. The returned future does
    /// not borrow the feed, so notifications can be read while it runs, and
    /// succeeds only if the kernel ends the dump with `NLMSG_DONE`. Dropping
    /// it before then leaves the dump running in the kernel; the feed must
    /// not be asked for another dump afterwards.
    ///
    /// An IPv4 dump shows the result of every flush reported
    /// ([`Notification::Flushed`]) before this call.
    fn dump(
        &mut self,
        family: Family,
        keep: Keep,
    ) -> impl Future<Output = Result<DumpReport, DumpError>> + Send + 'static;

    /// Reads back the IPv6 sibling sets in `slots` from the routes `filter`
    /// selects. Each set comes as one message decodes it: the route the
    /// message describes first, then its siblings (see
    /// `RouteMirror::redescribe`). Like [`dump`](Self::dump), the future
    /// does not borrow the feed, and it succeeds only if the read ends with
    /// `NLMSG_DONE`. Dropping it abandons the read; that must not affect the
    /// feed.
    fn reread(
        &mut self,
        filter: RereadFilter,
        slots: HashSet<RouteSlotV6>,
    ) -> impl Future<Output = Result<Vec<Vec<KernelRouteV6>>, DumpError>> + Send + 'static;
}

/// Opens connections subscribed to IPv4 and IPv6 route notifications.
pub(crate) trait RouteSource: Send {
    type Feed: RouteFeed;

    /// Opens a socket and subscribes it to route notifications.
    ///
    /// # Errors
    ///
    /// The socket could not be opened, bound or configured.
    fn connect(&mut self) -> io::Result<Self::Feed>;
}

// ── Shared state ──────────────────────────────────────────────────────────────

/// What the supervisor publishes: the snapshot, a change signal, and the
/// status.
#[derive(Clone)]
pub(crate) struct Shared {
    pub(crate) snapshot: Arc<RwLock<FibSnapshot>>,
    pub(crate) change_tx: watch::Sender<()>,
    pub(crate) status_tx: watch::Sender<FibStatus>,
}

impl Shared {
    /// An empty snapshot in the [`Starting`](SnapshotHealth::Starting) state,
    /// with receivers for the change signal and the status.
    pub(crate) fn new() -> (Self, watch::Receiver<()>, watch::Receiver<FibStatus>) {
        let (change_tx, change_rx) = watch::channel(());
        let (status_tx, status_rx) = watch::channel(FibStatus::STARTING);
        let shared = Self {
            snapshot: Arc::new(RwLock::new(FibSnapshot::new())),
            change_tx,
            status_tx,
        };
        (shared, change_rx, status_rx)
    }

    /// Applies one notification to the live snapshot. Returns the slot to
    /// re-read, if any (see [`apply_update`]).
    fn apply(&self, update: &impl RouteUpdate) -> Option<RouteSlotV6> {
        let (changed, reread) = {
            let mut snapshot = self.snapshot.write().expect("FibSnapshot poisoned");
            let (changed, reread) = apply_update(&mut snapshot, update);
            if changed {
                snapshot.bump();
            }
            (changed, reread)
        };
        if changed {
            let _ = self.change_tx.send(());
        }
        reread
    }

    /// Replaces the live snapshot with a freshly dumped one, and signals a
    /// change if any tracked route differs.
    ///
    /// The comparison runs under a read lock (this task is the only writer),
    /// the swap is a move under the write lock, and the old snapshot is freed
    /// after the lock is released.
    pub(super) fn install(&self, mut fresh: FibSnapshot) {
        let first = self.status_tx.borrow().resyncs == 0;
        // Only tracked routes matter to lookups: a full BGP table that moved
        // between dumps must not wake every watcher.
        let changed = first
            || !self
                .snapshot
                .read()
                .expect("FibSnapshot poisoned")
                .same_tracked(&fresh);
        let old = {
            let mut snapshot = self.snapshot.write().expect("FibSnapshot poisoned");
            fresh.generation = snapshot.generation + u64::from(changed);
            mem::replace(&mut *snapshot, fresh)
        };
        drop(old);
        self.status_tx.send_modify(|s| s.resyncs += 1);
        if changed {
            let _ = self.change_tx.send(());
        }
    }

    fn degrade(&self, cause: DegradedCause) {
        let now = wall_clock();
        self.status_tx.send_modify(|s| {
            if cause.is_loss() {
                s.losses += 1;
            }
            s.health = match s.health {
                SnapshotHealth::Degraded {
                    since, attempts, ..
                } => SnapshotHealth::Degraded {
                    since,
                    cause,
                    attempts,
                },
                SnapshotHealth::Starting | SnapshotHealth::Ready { .. } => {
                    SnapshotHealth::Degraded {
                        since: now,
                        cause,
                        attempts: 0,
                    }
                }
            };
        });
    }

    /// A flush was reported while a dump runs. The dump is read to its end
    /// before anything else is done about it, so a snapshot that was ready
    /// says at once that it is not.
    fn flushed(&self) {
        if self.status_tx.borrow().health.is_ready() {
            self.degrade(DegradedCause::RoutesFlushed);
        }
    }

    fn begin_attempt(&self) {
        self.status_tx.send_if_modified(|s| match &mut s.health {
            SnapshotHealth::Degraded { attempts, .. } => {
                *attempts = attempts.saturating_add(1);
                true
            }
            _ => false,
        });
    }

    /// Records how a check ended.
    fn checked(&self, outcome: impl FnOnce(&mut SnapshotChecks) -> &mut u64) {
        self.status_tx.send_modify(|s| *outcome(&mut s.checks) += 1);
    }

    /// How the live snapshot differs from `dumped`, a dump of `family`, for
    /// lookups and own addresses.
    fn divergence(&self, family: Family, dumped: &FibSnapshot) -> Option<Divergence> {
        let live = self.snapshot.read().expect("FibSnapshot poisoned");
        let (table, local) = match family {
            Family::V4 => (
                live.v4.differing(&dumped.v4),
                live.local_v4.differing(&dumped.local_v4),
            ),
            Family::V6 => (
                live.v6.differing(&dumped.v6),
                live.local_v6.differing(&dumped.local_v6),
            ),
        };
        Some(Divergence {
            entries: table.0 + local.0,
            example: table.1.or(local.1)?,
        })
    }

    fn generation(&self) -> u64 {
        self.snapshot
            .read()
            .expect("FibSnapshot poisoned")
            .generation
    }

    pub(super) fn ready(&self) {
        let since = wall_clock();
        self.status_tx
            .send_modify(|s| s.health = SnapshotHealth::Ready { since });
    }
}

/// Applies `update` to `snapshot`. Returns whether the snapshot changed, and
/// the deleted route's slot if its set is now headed by a route whose
/// protocol is inferred: that is the route the kernel now describes. With a
/// known head a read would only repeat what is known.
///
/// The slot is returned even if no tracked route changed: deleting the BGP
/// route that heads a set changes nothing tracked, yet the kernel then
/// describes the next sibling.
pub(super) fn apply_update(
    snapshot: &mut FibSnapshot,
    update: &impl RouteUpdate,
) -> (bool, Option<RouteSlotV6>) {
    let changed = update.apply(snapshot);
    let reread = update
        .deleted_v6()
        .filter(|slot| snapshot.v6.inferred_set_head(slot).is_some());
    (changed, reread)
}

/// Groups the slots whose set is still headed by an inferred route by the
/// read that will cover them: the head's table and device
/// (`fib6_info_uses_dev` lets a device filter match a set through any
/// sibling). Slots that later notifications have settled are dropped.
pub(super) fn reread_groups(
    snapshot: &FibSnapshot,
    slots: HashSet<RouteSlotV6>,
) -> HashMap<RereadFilter, HashSet<RouteSlotV6>> {
    let mut groups: HashMap<RereadFilter, HashSet<RouteSlotV6>> = HashMap::new();
    for slot in slots {
        let Some(head) = snapshot.v6.inferred_set_head(&slot) else {
            continue;
        };
        let oif = match head.next_hop {
            NextHopV6::Path(p) => p.oif,
            NextHopV6::Object(_) => None,
        };
        groups
            .entry(RereadFilter {
                table: slot.table,
                oif,
            })
            .or_default()
            .insert(slot);
    }
    groups
}

/// `std` time that follows tokio's clock, so paused-time tests stay coherent.
fn wall_clock() -> std::time::Instant {
    Instant::now().into_std()
}

// ── Retry pacing ──────────────────────────────────────────────────────────────

/// The position in a [`ResyncBackoff`] sequence.
struct Retry {
    policy: ResyncBackoff,
    attempt: u32,
    ready_at: Option<Instant>,
}

impl Retry {
    fn new(policy: ResyncBackoff) -> Self {
        Self {
            policy,
            attempt: 0,
            ready_at: None,
        }
    }

    /// The delay before the next attempt. The sequence restarts only if the
    /// snapshot had been ready for at least the maximum delay.
    fn next_delay(&mut self) -> Duration {
        if self
            .ready_at
            .take()
            .is_some_and(|t| t.elapsed() >= self.policy.max())
        {
            self.attempt = 0;
        }
        let delay = self.policy.delay(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    fn ready(&mut self) {
        self.ready_at = Some(Instant::now());
    }
}

// ── Supervisor ────────────────────────────────────────────────────────────────

/// Timing for [`supervise`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pacing {
    pub(crate) backoff: ResyncBackoff,
    pub(crate) dump_timeout: DumpTimeout,
    pub(crate) check_interval: CheckInterval,
}

/// Runs until dropped, keeping `shared` in step with the kernel.
///
/// Returns only if the very first [`RouteSource::connect`] fails: that means
/// this process cannot use netlink at all (for example a sandbox that forbids
/// the socket), which retrying will not fix. Every later failure is retried
/// with backoff delays and reported through the status.
pub(crate) async fn supervise<S: RouteSource>(
    mut source: S,
    shared: Shared,
    pacing: Pacing,
) -> io::Error {
    let mut feed = match source.connect() {
        Ok(feed) => feed,
        Err(e) => {
            shared.degrade(DegradedCause::ConnectFailed(IoFailure::from(&e)));
            return e;
        }
    };
    let mut retry = Retry::new(pacing.backoff);
    loop {
        run_connection(feed, &shared, &mut retry, pacing).await;
        feed = reconnect(&mut source, &shared, &mut retry).await;
    }
}

/// Opens a new connection, waiting before every attempt.
async fn reconnect<S: RouteSource>(source: &mut S, shared: &Shared, retry: &mut Retry) -> S::Feed {
    loop {
        time::sleep(retry.next_delay()).await;
        match source.connect() {
            Ok(feed) => return feed,
            Err(e) => shared.degrade(DegradedCause::ConnectFailed(IoFailure::from(&e))),
        }
    }
}

/// Resynchronizes and then follows notifications on one connection, until
/// the connection is lost or must be replaced. Dropping `feed` on return
/// closes the connection.
async fn run_connection<F: RouteFeed>(
    mut feed: F,
    shared: &Shared,
    retry: &mut Retry,
    pacing: Pacing,
) {
    loop {
        shared.begin_attempt();
        match resync(&mut feed, shared, pacing.dump_timeout).await {
            Attempt::Ready => {
                shared.ready();
                retry.ready();
            }
            Attempt::Retry(cause) => {
                shared.degrade(cause);
                if settle(&mut feed, shared, retry.next_delay()).await.is_err() {
                    shared.degrade(DegradedCause::ConnectionLost);
                    return;
                }
                continue;
            }
            Attempt::Reconnect(cause) => {
                shared.degrade(cause);
                return;
            }
        }

        // The snapshot mirrors the kernel; keep it that way.
        match follow(&mut feed, shared, pacing).await {
            Followed::Resync(cause) => {
                shared.degrade(cause);
                // The wait also folds the many links of one failure into one
                // dump, and bounds what a flapping link costs.
                if settle(&mut feed, shared, retry.next_delay()).await.is_err() {
                    shared.degrade(DegradedCause::ConnectionLost);
                    return;
                }
            }
            Followed::Reconnect(cause) => {
                shared.degrade(cause);
                return;
            }
        }
    }
}

/// Why [`follow`] stopped.
#[derive(Debug)]
enum Followed {
    /// The snapshot may be wrong; the connection is still good.
    Resync(DegradedCause),
    /// The connection ended, or must be replaced because a dump was abandoned
    /// on it.
    Reconnect(DegradedCause),
}

impl Followed {
    const OVERRUN: Self = Self::Resync(DegradedCause::NotificationsLost);
    const FLUSHED: Self = Self::Resync(DegradedCause::RoutesFlushed);
    const CLOSED: Self = Self::Reconnect(DegradedCause::ConnectionLost);
}

/// The most notifications applied ahead of a pending re-read (see the module
/// docs). A connection task on another thread can keep refilling the
/// channel, so the read must not wait for it to empty.
pub(super) const REREAD_BATCH: usize = 1024;

/// Applies notifications to the live snapshot as they arrive, re-reading
/// sibling sets and checking the snapshot as the module docs describe, until
/// it may be wrong or the feed ends.
async fn follow<F: RouteFeed>(feed: &mut F, shared: &Shared, pacing: Pacing) -> Followed {
    let dump_timeout = pacing.dump_timeout;
    let mut checker = Checker::new(pacing);
    let next_check = time::sleep(pacing.check_interval.get());
    tokio::pin!(next_check);
    loop {
        let notification = tokio::select! {
            // A queue that never empties must not hold back the check.
            biased;
            () = &mut next_check => match checker.check(feed, shared).await {
                Ok(wait) => {
                    next_check.as_mut().reset(Instant::now() + wait);
                    continue;
                }
                Err(followed) => return followed,
            },
            notification = feed.next() => notification,
        };
        let update = match notification {
            Some(Notification::Route(update)) => update,
            Some(Notification::Overrun) => return Followed::OVERRUN,
            Some(Notification::Flushed) => return Followed::FLUSHED,
            None => return Followed::CLOSED,
        };
        let mut reread: HashSet<RouteSlotV6> = shared.apply(&update).into_iter().collect();
        if !reread.is_empty() {
            for _ in 1..REREAD_BATCH {
                match feed.try_next() {
                    Received::Notification(Notification::Route(update)) => {
                        reread.extend(shared.apply(&update));
                    }
                    Received::Notification(Notification::Overrun) => return Followed::OVERRUN,
                    // The dump that follows describes every set afresh.
                    Received::Notification(Notification::Flushed) => return Followed::FLUSHED,
                    Received::Empty => break,
                    Received::Closed => return Followed::CLOSED,
                }
            }
            reread_sets(feed, shared, reread, dump_timeout).await;
        }
        coop::consume_budget().await;
    }
}

/// How long after a dump that differs from the snapshot a second one is made
/// (see the module docs).
pub(super) const CONFIRM_DELAY: Duration = Duration::from_secs(1);

/// The periodic checks of one ready snapshot (see the module docs).
struct Checker {
    interval: CheckInterval,
    dump_timeout: DumpTimeout,
    /// The family to check next.
    family: Family,
    /// The snapshot's generation when a dump last differed from it, until a
    /// second dump settles why.
    suspected_at: Option<u64>,
}

impl Checker {
    fn new(pacing: Pacing) -> Self {
        Self {
            interval: pacing.check_interval,
            dump_timeout: pacing.dump_timeout,
            family: Family::V4,
            suspected_at: None,
        }
    }

    /// Dumps one family and compares it. Returns how long to wait for the
    /// next call, or why the snapshot cannot be followed any longer.
    async fn check<F: RouteFeed>(
        &mut self,
        feed: &mut F,
        shared: &Shared,
    ) -> Result<Duration, Followed> {
        let family = self.family;
        let start = Instant::now();
        let mut seen = Seen::default();
        // What was received before the dump is no sign of a change during it.
        // Past the cap the rest counts as one: conservative, never wrong.
        drain(feed, shared, &mut seen, |_| {}).map_err(|e| Self::cut_short(shared, e))?;
        if seen.flushed {
            return Err(Self::cut_short(shared, Followed::FLUSHED));
        }
        let mut changed = false;
        let mut on_route = |update: F::Update| changed |= update.family() == family;
        let dumped = dump_family(
            feed,
            shared,
            family,
            Keep::Used,
            self.dump_timeout,
            &mut seen,
            &mut on_route,
        )
        .await
        .map_err(|cause| Self::cut_short(shared, Followed::Reconnect(cause)))?;
        let emptied =
            drain(feed, shared, &mut seen, on_route).map_err(|e| Self::cut_short(shared, e))?;
        if seen.flushed {
            return Err(Self::cut_short(shared, Followed::FLUSHED));
        }
        // Deletes applied above can leave sets to re-read, as in `follow`.
        if !seen.reread.is_empty() {
            let sets = mem::take(&mut seen.reread);
            reread_sets(feed, shared, sets, self.dump_timeout).await;
        }

        let suspected_at = self.suspected_at.take();
        let report = match dumped {
            Ok(report) => report,
            // The connection task has ended; the feed says so next.
            Err(DumpError::ConnectionLost) => {
                return Err(Self::cut_short(shared, Followed::CLOSED));
            }
            // The dump has ended too, so the socket is free.
            Err(DumpError::Failed(_)) => {
                shared.checked(|c| &mut c.failed);
                return Ok(self.next_family(start));
            }
        };
        let changed = changed || !emptied || report.interrupted;
        match shared.divergence(family, &report.routes) {
            None => shared.checked(|c| &mut c.matched),
            Some(_) if changed => shared.checked(|c| &mut c.inconclusive),
            Some(divergence) => {
                let generation = shared.generation();
                match suspected_at {
                    None => {
                        self.suspected_at = Some(generation);
                        return Ok(CONFIRM_DELAY);
                    }
                    Some(at) if at == generation => {
                        shared.checked(|c| &mut c.diverged);
                        return Err(Followed::Resync(DegradedCause::Diverged(divergence)));
                    }
                    Some(_) => shared.checked(|c| &mut c.inconclusive),
                }
            }
        }
        Ok(self.next_family(start))
    }

    /// Counts a check that ends with the snapshot's readiness.
    fn cut_short(shared: &Shared, followed: Followed) -> Followed {
        shared.checked(|c| &mut c.failed);
        followed
    }

    fn next_family(&mut self, start: Instant) -> Duration {
        self.family = match self.family {
            Family::V4 => Family::V6,
            Family::V6 => Family::V4,
        };
        self.interval.after(start.elapsed())
    }
}

/// Re-reads the sibling sets in `slots` and applies them, then signals a
/// change if a tracked route changed. The snapshot lock is not held while the
/// kernel is read; notifications that arrive meanwhile wait in the feed and
/// are applied afterwards, in order.
async fn reread_sets<F: RouteFeed>(
    feed: &mut F,
    shared: &Shared,
    slots: HashSet<RouteSlotV6>,
    dump_timeout: DumpTimeout,
) {
    let groups = reread_groups(
        &shared.snapshot.read().expect("FibSnapshot poisoned"),
        slots,
    );
    let mut changed = false;
    for (filter, slots) in groups {
        let read = feed.reread(filter, slots);
        let Ok(Ok(sets)) = time::timeout(dump_timeout.get(), read).await else {
            continue;
        };
        let mut snapshot = shared.snapshot.write().expect("FibSnapshot poisoned");
        let mut redescribed = false;
        for set in sets {
            redescribed |= snapshot.v6.redescribe(set);
        }
        if redescribed {
            snapshot.bump();
        }
        changed |= redescribed;
    }
    if changed {
        let _ = shared.change_tx.send(());
    }
}

/// The feed ended.
struct Closed;

/// Waits `delay` while still applying notifications to the live snapshot.
async fn settle<F: RouteFeed>(
    feed: &mut F,
    shared: &Shared,
    delay: Duration,
) -> Result<(), Closed> {
    let deadline = time::sleep(delay);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => return Ok(()),
            notification = feed.next() => match notification {
                // The dump that follows the wait describes every set afresh.
                Some(Notification::Route(update)) => {
                    shared.apply(&update);
                }
                Some(Notification::Overrun) => shared.degrade(DegradedCause::NotificationsLost),
                // The dump that follows shows its result.
                Some(Notification::Flushed) => {}
                None => return Err(Closed),
            },
        }
        coop::consume_budget().await;
    }
}

/// How a resynchronization attempt ended.
#[derive(Debug)]
enum Attempt {
    /// A consistent fresh snapshot was installed.
    Ready,
    /// Try again on the same connection: an overrun abandoned the attempt
    /// after its dumps had finished (nothing installed), or the installed
    /// snapshot may miss routes.
    Retry(DegradedCause),
    /// The connection must be replaced: it ended, a dump failed, or a dump
    /// was abandoned while still running in the kernel (nothing installed).
    Reconnect(DegradedCause),
}

impl From<DumpError> for Attempt {
    fn from(e: DumpError) -> Self {
        Self::Reconnect(match e {
            DumpError::Failed(e) => DegradedCause::DumpFailed(IoFailure::from(&e)),
            DumpError::ConnectionLost => DegradedCause::ConnectionLost,
        })
    }
}

/// The most notifications one drain of already-received notifications reads.
/// A connection task on another thread can keep refilling the channel, so an
/// unbounded drain might never end.
const DRAIN_LIMIT: usize = 65_536;

/// What was read from the feed besides route changes.
#[derive(Default)]
struct Seen {
    flushed: bool,
    /// Sets to re-read, as [`apply_update`] gives them.
    reread: HashSet<RouteSlotV6>,
}

/// Applies the notifications already received to the live snapshot, and
/// passes each on. Returns whether it read them all: at most [`DRAIN_LIMIT`].
fn drain<F: RouteFeed>(
    feed: &mut F,
    shared: &Shared,
    seen: &mut Seen,
    mut on_route: impl FnMut(F::Update),
) -> Result<bool, Followed> {
    for _ in 0..DRAIN_LIMIT {
        match feed.try_next() {
            Received::Notification(Notification::Route(update)) => {
                seen.reread.extend(shared.apply(&update));
                on_route(update);
            }
            Received::Notification(Notification::Overrun) => return Err(Followed::OVERRUN),
            Received::Notification(Notification::Flushed) => seen.flushed = true,
            Received::Empty => return Ok(true),
            Received::Closed => return Err(Followed::CLOSED),
        }
    }
    Ok(false)
}

/// Dumps `family`, meanwhile applying notifications to the live snapshot and
/// passing each on. The outer error is why the dump was abandoned: it may
/// still be running, so the connection must be replaced.
async fn dump_family<F: RouteFeed>(
    feed: &mut F,
    shared: &Shared,
    family: Family,
    keep: Keep,
    dump_timeout: DumpTimeout,
    seen: &mut Seen,
    mut on_route: impl FnMut(F::Update),
) -> Result<Result<DumpReport, DumpError>, DegradedCause> {
    let dump = feed.dump(family, keep);
    let deadline_at = Instant::now() + dump_timeout.get();
    let deadline = time::sleep_until(deadline_at);
    tokio::pin!(dump, deadline);
    loop {
        // Checked against the clock too: a timer is only marked as fired
        // when the runtime services its time driver, which a busy loop
        // can postpone.
        if Instant::now() >= deadline_at {
            return Err(DegradedCause::DumpStalled);
        }
        tokio::select! {
            // The dump and the deadline are polled before every
            // notification, so a queue that never empties cannot hold
            // them back (tokio's select "Fairness" docs). An overrun
            // queued before NLMSG_DONE is still seen before the dump is
            // used: the drain that follows reads it.
            biased;
            result = &mut dump => return Ok(result),
            () = &mut deadline => return Err(DegradedCause::DumpStalled),
            notification = feed.next() => match notification {
                Some(Notification::Route(update)) => {
                    seen.reread.extend(shared.apply(&update));
                    on_route(update);
                }
                Some(Notification::Flushed) => {
                    seen.flushed = true;
                    shared.flushed();
                }
                // The dump may also have stopped for good.
                Some(Notification::Overrun) => return Err(DegradedCause::NotificationsLost),
                None => return Err(DegradedCause::ConnectionLost),
            },
        }
        // The feed's channel does not take part in tokio's cooperative
        // budget; without this a busy channel never yields the thread,
        // and on a current-thread runtime the deadline's timer never
        // fires.
        coop::consume_budget().await;
    }
}

impl From<Followed> for Attempt {
    fn from(f: Followed) -> Self {
        match f {
            Followed::Resync(cause) => Self::Retry(cause),
            Followed::Reconnect(cause) => Self::Reconnect(cause),
        }
    }
}

/// Dumps both families into a fresh snapshot and installs it.
async fn resync<F: RouteFeed>(feed: &mut F, shared: &Shared, dump_timeout: DumpTimeout) -> Attempt {
    // Step 1: everything received so far predates the dump requests, and a
    // flush among it shows in the IPv4 dump, not yet requested. Past
    // the cap the rest is read during the IPv4 dump, where an IPv4 change
    // counts against consistency: conservative, never wrong. The dumps
    // describe every sibling set afresh, so none is re-read.
    if let Err(e) = drain(feed, shared, &mut Seen::default(), |_| {}) {
        return e.into();
    }

    let mut fresh = FibSnapshot::new();
    let mut consistent = true;
    // Step 2: IPv4, then IPv6.
    for family in [Family::V4, Family::V6] {
        let mut seen = Seen::default();
        // Notifications that arrive while the dump runs, in order.
        let mut during = Vec::new();
        let dumped = dump_family(
            feed,
            shared,
            family,
            Keep::All,
            dump_timeout,
            &mut seen,
            |update| during.push(update),
        )
        .await;
        let report = match dumped {
            Ok(Ok(report)) => report,
            Ok(Err(e)) => return e.into(),
            // Step 3: abandoned while it may still be running.
            Err(cause) => return Attempt::Reconnect(cause),
        };
        consistent &= !report.interrupted;
        match family {
            Family::V4 => {
                fresh.v4 = report.routes.v4;
                fresh.local_v4 = report.routes.local_v4;
            }
            Family::V6 => {
                fresh.v6 = report.routes.v6;
                fresh.local_v6 = report.routes.local_v6;
            }
        }

        // With IPv4 dumped first, an IPv4 notification is always newer than
        // the IPv4 dump, while an IPv6 one is newer than the IPv6 dump only
        // once that dump is done.
        let dumped = |f: Family| f == Family::V4 || family == Family::V6;
        let mut replay = |update: F::Update| {
            let f = update.family();
            consistent &= f != family;
            if dumped(f) {
                update.apply(&mut fresh);
            }
        };
        during.into_iter().for_each(&mut replay);
        // Step 3, with the dump already finished, if this fails. A capped
        // drain cannot tell what is left from what arrived during the dump,
        // so stopping at the cap counts as inconsistent; the rest is applied
        // after the install, in order.
        match drain(feed, shared, &mut seen, replay) {
            Ok(emptied) => consistent &= emptied && !seen.flushed,
            Err(e) => return e.into(),
        }
    }

    // Steps 4 and 5.
    shared.install(fresh);
    if consistent {
        Attempt::Ready
    } else {
        Attempt::Retry(DegradedCause::DumpInconsistent)
    }
}

#[cfg(test)]
mod tests;
