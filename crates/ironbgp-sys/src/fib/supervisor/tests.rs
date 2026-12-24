//! Supervisor tests against a scripted fake kernel.
//!
//! The fake keeps the "true" routing table and delivers a notification for
//! every change that actually changes it (the kernel rejects a duplicate add
//! with `EEXIST` and a delete of an absent route with `ESRCH`, and notifies
//! neither). Faults are injected the ways netlink(7), the kernel dump code and
//! `netlink-proto` 0.12 say they surface (see the module docs of
//! `supervisor.rs`):
//!
//! - a full receive buffer starts a congestion episode: one `Overrun`
//!   (`ENOBUFS`), then every notification is dropped until the reader has
//!   read the queue to the end (`netlink_overrun`, `netlink_broadcast_deliver`
//!   and `netlink_rcv_wake` in `net/netlink/af_netlink.c`);
//! - a flush removes an IPv4 route and says only that there was one
//!   (`fib_table_flush`);
//! - a terminated connection ends the feed;
//! - a dump can fail with an errno, stop without `NLMSG_DONE`, carry
//!   `NLM_F_DUMP_INTR`, race a change, or (like `fib6_dump_table` restarting
//!   after a tree change) skip an unchanged route while a change is notified.
//!
//! Time is paused (`start_paused`), so every backoff is exact and the tests
//! run instantly. The property is checked at quiescent points: when no task
//! can run, a feed has been read to the end, so a `Ready` status must mean the
//! snapshot equals the fake kernel's table.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    io,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use proptest::prelude::*;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

use super::*;
use crate::fib::{
    FibSnapshot, KernelRouteV4, KernelRouteV6, Position, RTPROT_BGP,
    health::{CheckInterval, DegradedCause, DumpTimeout, FibStatus, ResyncBackoff, SnapshotHealth},
};

// ── Routes ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Route {
    V4(KernelRouteV4),
    V6(KernelRouteV6),
    /// One of the host's addresses, in table `local`.
    Own4(KernelRouteV4),
    Own6(KernelRouteV6),
}

/// A unicast route, built the way the snapshot's own tests build one.
fn v4(network: &str, len: u8, metric: u32) -> Route {
    Route::V4(crate::fib::tests::r4(network, len, metric))
}

fn v6(network: &str, len: u8, metric: u32) -> Route {
    Route::V6(crate::fib::tests::r6(network, len, metric))
}

fn own4(address: &str) -> Route {
    let mut route = crate::fib::tests::r4(address, 32, 0);
    route.slot.table = crate::fib::TableId::new(255).unwrap();
    route.kind = 2; // RTN_LOCAL
    Route::Own4(route)
}

fn own6(address: &str) -> Route {
    let mut route = crate::fib::tests::r6(address, 128, 0);
    route.slot.table = crate::fib::TableId::new(255).unwrap();
    route.kind = 2;
    Route::Own6(route)
}

/// A small universe of distinct routes, both families, some sharing a prefix.
fn universe() -> Vec<Route> {
    vec![
        v4("10.0.0.0", 8, 100),
        v4("10.1.0.0", 16, 10),
        v4("10.1.0.0", 16, 20),
        v4("192.0.2.0", 24, 0),
        v6("2001:db8::", 32, 1024),
        v6("2001:db8:1::", 48, 10),
        v6("2001:db8:1::", 48, 20),
        v6("fd00::", 8, 1),
        own4("10.1.0.1"),
        own6("2001:db8:1::1"),
    ]
}

#[derive(Debug, Clone)]
enum Change {
    Add(Route),
    Del(Route),
}

impl Change {
    fn route(&self) -> &Route {
        match self {
            Self::Add(r) | Self::Del(r) => r,
        }
    }
}

impl RouteUpdate for Change {
    fn family(&self) -> Family {
        match self.route() {
            Route::V4(_) | Route::Own4(_) => Family::V4,
            Route::V6(_) | Route::Own6(_) => Family::V6,
        }
    }

    fn apply(&self, s: &mut FibSnapshot) -> bool {
        match self {
            Self::Add(Route::V4(r)) => s.v4.insert(r.clone(), Position::Back),
            Self::Add(Route::V6(r)) => s.v6.insert(r.clone(), Position::Back),
            Self::Del(Route::V4(r)) => s.v4.remove(r),
            Self::Del(Route::V6(r)) => s.v6.remove(r),
            Self::Add(Route::Own4(r)) => s.local_v4.insert(r.clone(), Position::Back),
            Self::Add(Route::Own6(r)) => s.local_v6.insert(r.clone(), Position::Back),
            Self::Del(Route::Own4(r)) => s.local_v4.remove(r),
            Self::Del(Route::Own6(r)) => s.local_v6.remove(r),
        }
    }

    fn deleted_v6(&self) -> Option<RouteSlotV6> {
        match self {
            Self::Del(Route::V6(r)) => Some(r.slot),
            _ => None,
        }
    }
}

// ── Fake kernel ───────────────────────────────────────────────────────────────

/// What one dump request does.
#[derive(Debug)]
enum DumpAct {
    Normal,
    /// The kernel answers with this errno.
    Fail(i32),
    /// Half the routes, then the connection ends without `NLMSG_DONE`.
    Truncate,
    /// The kernel sets `NLM_F_DUMP_INTR`; nothing is actually missed.
    FlagInterrupted,
    /// The table changes while the dump runs; the dump shows the result.
    ChangeDuring(Change),
    /// The table changes while the dump runs and, if it really changed, the
    /// dump skips the first other route of the family it is dumping.
    SkipDuring(Change),
    /// The table changes while the dump runs, but its notification is
    /// dropped (`ENOBUFS`).
    OverrunDuring(Change),
    /// This route is flushed after the dump has listed it.
    FlushAfter(Route),
    /// The table changes just before the dump ends, which shows the result;
    /// the notification is sent this long after it.
    NotifyLate(Change, Duration),
    /// The dump lists the table, and ends only when the sender says so.
    ListThenGate(oneshot::Receiver<()>),
    /// Waits for the sender before answering.
    Gate(oneshot::Receiver<()>),
    /// Never answers: `netlink_dump` could not queue its next chunk and
    /// nothing else is read that would make `netlink_recvmsg` retry it.
    Stall,
    /// These no-op notifications become ready while the dump runs, readable
    /// by `try_next` too.
    FloodDuring(Vec<Change>),
}

/// What one re-read does.
#[derive(Debug)]
enum RereadAct {
    /// The kernel lists these sets.
    Answer(Vec<Vec<KernelRouteV6>>),
    /// The kernel answers with this errno.
    Fail(i32),
    /// Never answers.
    Stall,
}

struct FeedSlot {
    tx: Option<mpsc::UnboundedSender<Notification<Change>>>,
    /// Notifications that will find the receive buffer full.
    dropping: usize,
    /// `NETLINK_S_CONGESTED`: every notification is dropped until the reader
    /// empties the queue.
    congested: bool,
    /// `cb_running`: a dump was requested and has not ended.
    dump_running: bool,
}

#[derive(Default)]
struct Kernel {
    truth: FibSnapshot,
    feeds: Vec<FeedSlot>,
    /// Errno for each of the next connection attempts, which fail.
    connect_failures: VecDeque<i32>,
    dump_script: VecDeque<DumpAct>,
    connect_times: Vec<Instant>,
    /// Notifications that are always ready to read, ahead of the real ones,
    /// like a channel a connection task on another thread keeps refilling.
    flood: VecDeque<Change>,
    /// Whether `try_next` also serves the flood (otherwise only `next`).
    flood_in_try_next: bool,
    /// Blocking work per flooded notification read by `next`.
    flood_cost: Duration,
    /// Flooded notifications still unread when the IPv6 dump was requested.
    flood_left_at_v6_dump: Option<usize>,
    dump_times: Vec<Instant>,
    dumped: Vec<Family>,
    /// What the next re-reads do; an unscripted one lists nothing.
    reread_script: VecDeque<RereadAct>,
    /// Every re-read requested, in order.
    rereads: Vec<(RereadFilter, HashSet<RouteSlotV6>)>,
}

impl Kernel {
    /// Changes the table and notifies every live socket, unless the change is
    /// a no-op.
    fn change(&mut self, change: &Change) -> bool {
        // Not `apply`'s answer: that says whether a tracked route changed,
        // and a BGP route's add or delete changes none, yet is notified.
        let size = |t: &FibSnapshot| {
            let own = (t.local_v4.len(), t.local_v6.len());
            (t.v4.len(), t.v6.len(), own)
        };
        let before = size(&self.truth);
        change.apply(&mut self.truth);
        if size(&self.truth) == before {
            return false;
        }
        self.notify(&Notification::Route(change.clone()));
        true
    }

    /// Removes an IPv4 route as `fib_table_flush` does: what is notified does
    /// not name it.
    fn flush(&mut self, route: &Route) {
        assert_eq!(Change::Del(route.clone()).family(), Family::V4);
        Change::Del(route.clone()).apply(&mut self.truth);
        self.notify(&Notification::Flushed);
    }

    /// Changes the table and tells nobody.
    fn change_silently(&mut self, change: &Change) {
        change.apply(&mut self.truth);
    }

    /// Sends this to every live socket that is not congested.
    fn notify(&mut self, notification: &Notification<Change>) {
        for slot in &mut self.feeds {
            let Some(tx) = &slot.tx else { continue };
            if slot.dropping > 0 || slot.congested {
                slot.dropping = slot.dropping.saturating_sub(1);
                if !slot.congested {
                    slot.congested = true;
                    let _ = tx.send(Notification::Overrun);
                }
            } else {
                let _ = tx.send(notification.clone());
            }
        }
    }

    /// `netlink_rcv_wake`: a read that leaves the queue empty ends congestion.
    fn read_to_end(&mut self, id: usize) {
        self.feeds[id].congested = false;
    }

    fn copy(&self, family: Family, into: &mut FibSnapshot, skip: Option<&Route>) {
        match family {
            Family::V4 => {
                into.local_v4 = self.truth.local_v4.clone();
                for r in self.truth.v4.iter() {
                    if skip != Some(&Route::V4(r.clone())) {
                        into.v4.insert(r.clone(), Position::Back);
                    }
                }
            }
            Family::V6 => {
                into.local_v6 = self.truth.local_v6.clone();
                for r in self.truth.v6.iter() {
                    if skip != Some(&Route::V6(r.clone())) {
                        into.v6.insert(r.clone(), Position::Back);
                    }
                }
            }
        }
    }

    fn routes(&self, family: Family) -> Vec<Route> {
        match family {
            Family::V4 => self.truth.v4.iter().cloned().map(Route::V4).collect(),
            Family::V6 => self.truth.v6.iter().cloned().map(Route::V6).collect(),
        }
    }
}

#[derive(Clone, Default)]
struct FakeKernel(Arc<Mutex<Kernel>>);

impl FakeKernel {
    fn with(routes: &[Route]) -> Self {
        let k = Self::default();
        for r in routes {
            k.change(&Change::Add(r.clone()));
        }
        k
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Kernel> {
        self.0.lock().unwrap()
    }

    fn change(&self, change: &Change) -> bool {
        self.lock().change(change)
    }

    fn add(&self, r: &Route) -> bool {
        self.change(&Change::Add(r.clone()))
    }

    fn del(&self, r: &Route) -> bool {
        self.change(&Change::Del(r.clone()))
    }

    fn flush(&self, r: &Route) {
        self.lock().flush(r);
    }

    /// The next `n` notifications to every live socket are dropped.
    fn lose_next(&self, n: usize) {
        for slot in &mut self.lock().feeds {
            slot.dropping += n;
        }
    }

    /// Every live connection ends.
    fn terminate(&self) {
        for slot in &mut self.lock().feeds {
            slot.tx = None;
        }
    }

    fn fail_connects(&self, errnos: &[i32]) {
        self.lock().connect_failures.extend(errnos);
    }

    fn script(&self, act: DumpAct) {
        self.lock().dump_script.push_back(act);
    }

    /// Makes `n` copies of `change` (which must change nothing) always ready
    /// to read, each costing `cost` of blocking work when `next` reads it.
    fn flood(&self, n: usize, change: &Change, cost: Duration) {
        let mut k = self.lock();
        k.flood = std::iter::repeat_n(change.clone(), n).collect();
        k.flood_cost = cost;
    }

    fn take_flood(&self, by_try_next: bool) -> Option<(Change, Duration)> {
        let mut k = self.lock();
        if by_try_next && !k.flood_in_try_next {
            return None;
        }
        let cost = k.flood_cost;
        k.flood.pop_front().map(|c| (c, cost))
    }

    fn script_reread(&self, act: RereadAct) {
        self.lock().reread_script.push_back(act);
    }

    fn rereads(&self) -> Vec<(RereadFilter, HashSet<RouteSlotV6>)> {
        self.lock().rereads.clone()
    }

    fn truth(&self) -> FibSnapshot {
        self.lock().truth.clone()
    }

    fn connects(&self) -> usize {
        self.lock().connect_times.len()
    }

    fn dumps(&self) -> usize {
        self.lock().dump_times.len()
    }
}

struct FakeSource(FakeKernel);

impl RouteSource for FakeSource {
    type Feed = FakeFeed;

    fn connect(&mut self) -> io::Result<FakeFeed> {
        let mut k = self.0.lock();
        k.connect_times.push(Instant::now());
        if let Some(errno) = k.connect_failures.pop_front() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        k.feeds.push(FeedSlot {
            tx: Some(tx),
            dropping: 0,
            congested: false,
            dump_running: false,
        });
        Ok(FakeFeed {
            id: k.feeds.len() - 1,
            rx,
            kernel: self.0.clone(),
        })
    }
}

struct FakeFeed {
    id: usize,
    rx: mpsc::UnboundedReceiver<Notification<Change>>,
    kernel: FakeKernel,
}

impl RouteFeed for FakeFeed {
    type Update = Change;

    async fn next(&mut self) -> Option<Notification<Change>> {
        // Ready at once, without yielding, like a non-empty channel.
        if let Some((change, cost)) = self.kernel.take_flood(false) {
            std::thread::sleep(cost);
            return Some(Notification::Route(change));
        }
        let n = self.rx.recv().await;
        if self.rx.is_empty() {
            self.kernel.lock().read_to_end(self.id);
        }
        n
    }

    fn try_next(&mut self) -> Received<Change> {
        if let Some((change, _)) = self.kernel.take_flood(true) {
            return Received::Notification(Notification::Route(change));
        }
        let received = match self.rx.try_recv() {
            Ok(n) => Received::Notification(n),
            Err(mpsc::error::TryRecvError::Empty) => Received::Empty,
            Err(mpsc::error::TryRecvError::Disconnected) => Received::Closed,
        };
        if self.rx.is_empty() {
            self.kernel.lock().read_to_end(self.id);
        }
        received
    }

    fn dump(
        &mut self,
        family: Family,
        _keep: Keep,
    ) -> impl Future<Output = Result<DumpReport, DumpError>> + Send + 'static {
        let kernel = self.kernel.clone();
        let id = self.id;
        let (act, busy) = {
            let mut k = kernel.lock();
            k.dump_times.push(Instant::now());
            k.dumped.push(family);
            if family == Family::V6 && k.flood_left_at_v6_dump.is_none() {
                k.flood_left_at_v6_dump = Some(k.flood.len());
            }
            // `__netlink_dump_start`: one dump per socket at a time.
            let busy = std::mem::replace(&mut k.feeds[id].dump_running, true);
            (k.dump_script.pop_front().unwrap_or(DumpAct::Normal), busy)
        };
        async move {
            if busy {
                return Err(DumpError::Failed(io::Error::from_raw_os_error(EBUSY)));
            }
            let mut listed = None;
            let act = match act {
                DumpAct::ListThenGate(rx) => {
                    let mut routes = FibSnapshot::new();
                    kernel.lock().copy(family, &mut routes, None);
                    listed = Some(routes);
                    let _ = rx.await;
                    DumpAct::Normal
                }
                DumpAct::Gate(rx) => {
                    let _ = rx.await;
                    DumpAct::Normal
                }
                DumpAct::Stall => std::future::pending().await,
                other => other,
            };
            let mut k = kernel.lock();
            // Only a dump that ends (NLMSG_DONE, an error) frees the socket.
            k.feeds[id].dump_running = false;
            if k.feeds[id].tx.is_none() {
                return Err(DumpError::ConnectionLost);
            }
            let mut report = DumpReport::default();
            if let Some(routes) = listed {
                report.routes = routes;
                return Ok(report);
            }
            let into = &mut report.routes;
            match act {
                DumpAct::Normal | DumpAct::Gate(_) | DumpAct::ListThenGate(_) | DumpAct::Stall => {
                    k.copy(family, into, None);
                }
                DumpAct::FloodDuring(changes) => {
                    k.flood = changes.into();
                    k.flood_in_try_next = true;
                    k.copy(family, into, None);
                }
                DumpAct::Fail(errno) => {
                    return Err(DumpError::Failed(io::Error::from_raw_os_error(errno)));
                }
                DumpAct::Truncate => {
                    let routes = k.routes(family);
                    for r in &routes[..routes.len() / 2] {
                        Change::Add(r.clone()).apply(into);
                    }
                    k.feeds[id].tx = None;
                    return Err(DumpError::ConnectionLost);
                }
                DumpAct::FlagInterrupted => {
                    k.copy(family, into, None);
                    report.interrupted = true;
                }
                DumpAct::ChangeDuring(c) => {
                    k.change(&c);
                    k.copy(family, into, None);
                }
                DumpAct::SkipDuring(c) => {
                    // Only a change to the tree being walked restarts the walk.
                    let skip = if k.change(&c) && c.family() == family {
                        k.routes(family).into_iter().find(|r| r != c.route())
                    } else {
                        None
                    };
                    k.copy(family, into, skip.as_ref());
                }
                DumpAct::NotifyLate(c, delay) => {
                    k.change_silently(&c);
                    k.copy(family, into, None);
                    let kernel = kernel.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        kernel.lock().notify(&Notification::Route(c));
                    });
                }
                DumpAct::FlushAfter(r) => {
                    k.copy(family, into, None);
                    k.flush(&r);
                }
                DumpAct::OverrunDuring(c) => {
                    k.feeds[id].dropping += 1;
                    k.change(&c);
                    k.copy(family, into, None);
                }
            }
            Ok(report)
        }
    }

    fn reread(
        &mut self,
        filter: RereadFilter,
        slots: HashSet<RouteSlotV6>,
    ) -> impl Future<Output = Result<Vec<Vec<KernelRouteV6>>, DumpError>> + Send + 'static {
        let act = {
            let mut k = self.kernel.lock();
            k.rereads.push((filter, slots));
            k.reread_script
                .pop_front()
                .unwrap_or(RereadAct::Answer(Vec::new()))
        };
        async move {
            match act {
                RereadAct::Answer(sets) => Ok(sets),
                RereadAct::Fail(errno) => {
                    Err(DumpError::Failed(io::Error::from_raw_os_error(errno)))
                }
                RereadAct::Stall => std::future::pending().await,
            }
        }
    }
}

// ── Harness ───────────────────────────────────────────────────────────────────

fn backoff() -> ResyncBackoff {
    ResyncBackoff::new(Duration::from_millis(10), Duration::from_secs(1)).unwrap()
}

const DUMP_TIMEOUT: Duration = Duration::from_secs(5);

/// Long enough that no check runs in a test that is not about them.
const NO_CHECKS: Duration = Duration::from_secs(1 << 30);

fn pacing(check_interval: Duration) -> Pacing {
    Pacing {
        backoff: backoff(),
        dump_timeout: DumpTimeout::new(DUMP_TIMEOUT).unwrap(),
        check_interval: CheckInterval::new(check_interval).unwrap(),
    }
}

struct Harness {
    kernel: FakeKernel,
    snapshot: Arc<RwLock<FibSnapshot>>,
    status: watch::Receiver<FibStatus>,
    changes: watch::Receiver<()>,
    task: JoinHandle<io::Error>,
}

impl Harness {
    fn start(kernel: &FakeKernel) -> Self {
        Self::start_checking(kernel, NO_CHECKS)
    }

    fn start_checking(kernel: &FakeKernel, every: Duration) -> Self {
        let (shared, changes, status) = Shared::new();
        let snapshot = shared.snapshot.clone();
        let task = tokio::spawn(supervise(FakeSource(kernel.clone()), shared, pacing(every)));
        Self {
            kernel: kernel.clone(),
            snapshot,
            status,
            changes,
            task,
        }
    }

    /// Starts and waits for the initial dump.
    async fn ready(kernel: &FakeKernel) -> Self {
        let mut h = Self::start(kernel);
        h.wait_ready().await;
        h
    }

    /// As [`ready`](Self::ready), with a check every [`CHECK`].
    async fn checked(kernel: &FakeKernel) -> Self {
        let mut h = Self::start_checking(kernel, CHECK);
        h.wait_ready().await;
        let _ = h.changes.borrow_and_update();
        h
    }

    /// `[matched, diverged, inconclusive, failed]`.
    fn checks(&self) -> [u64; 4] {
        let c = self.status().checks();
        [c.matched, c.diverged, c.inconclusive, c.failed]
    }

    fn status(&self) -> FibStatus {
        *self.status.borrow()
    }

    fn health(&self) -> SnapshotHealth {
        self.status().health()
    }

    fn snapshot(&self) -> FibSnapshot {
        self.snapshot.read().unwrap().clone()
    }

    fn agrees(&self) -> bool {
        self.snapshot() == self.kernel.truth()
    }

    async fn wait_for(&mut self, what: &str, pred: impl FnMut(&FibStatus) -> bool) -> FibStatus {
        let status = tokio::time::timeout(Duration::from_secs(600), self.status.wait_for(pred))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .expect("status channel open");
        *status
    }

    async fn wait_ready(&mut self) -> FibStatus {
        self.wait_for("Ready", |s| s.health().is_ready()).await
    }

    async fn wait_degraded(&mut self, cause: DegradedCause) -> FibStatus {
        self.wait_for(&format!("Degraded({cause:?})"), |s| {
            s.health().degraded_cause() == Some(cause)
        })
        .await
    }

    /// Lets every task run to quiescence and virtual time pass.
    async fn quiesce(&self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn reachable(s: &FibSnapshot, addr: &str) -> bool {
    match addr.parse().unwrap() {
        std::net::IpAddr::V4(a) => s.is_v4_reachable(a),
        std::net::IpAddr::V6(a) => s.is_v6_reachable(a),
    }
}

const ENOMEM: i32 = 12;
const EBUSY: i32 = 16;
const EMFILE: i32 = 24;

// ── Initial population ────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn initial_dump_mirrors_the_kernel_and_reports_ready() {
    let kernel = FakeKernel::with(&universe()[..6]);
    let mut h = Harness::start(&kernel);
    let status = h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!((status.resyncs(), status.losses()), (1, 0));
    assert_eq!(kernel.dumps(), 2, "one dump per family");
    assert!(
        h.changes.has_changed().unwrap(),
        "watchers learn of the dump"
    );
}

#[tokio::test(start_paused = true)]
async fn health_is_starting_and_the_snapshot_empty_until_the_first_dump() {
    let kernel = FakeKernel::with(&universe());
    let (gate, gated) = oneshot::channel();
    kernel.script(DumpAct::Gate(gated));
    let mut h = Harness::start(&kernel);
    h.quiesce(Duration::from_secs(5)).await;
    assert_eq!(h.health(), SnapshotHealth::Starting);
    assert_eq!(h.snapshot(), FibSnapshot::new());
    gate.send(()).unwrap();
    h.wait_ready().await;
    assert!(h.agrees());
}

#[tokio::test(start_paused = true)]
async fn an_empty_kernel_table_is_still_announced_once() {
    let mut h = Harness::start(&FakeKernel::default());
    h.wait_ready().await;
    assert!(h.changes.has_changed().unwrap());
}

#[tokio::test(start_paused = true)]
async fn notifications_after_the_dump_are_applied() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..2]);
    let h = Harness::ready(&kernel).await;
    kernel.add(&routes[4]);
    kernel.del(&routes[0]);
    h.quiesce(Duration::from_millis(1)).await;
    assert!(h.agrees());
    assert!(h.health().is_ready());
    assert_eq!(h.status().resyncs(), 1, "no redump for ordinary changes");
}

// ── Notification loss (ENOBUFS) ───────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn lost_notification_degrades_then_a_resync_restores_agreement() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..1]);
    let mut h = Harness::ready(&kernel).await;

    kernel.lose_next(1);
    kernel.add(&routes[3]); // 192.0.2.0/24, dropped
    let status = h.wait_degraded(DegradedCause::NotificationsLost).await;
    assert_eq!(status.losses(), 1);
    // Stale but flagged: the old snapshot still answers.
    let s = h.snapshot();
    assert!(
        !reachable(&s, "192.0.2.1"),
        "the dropped add is not known yet"
    );
    assert!(reachable(&s, "10.9.9.9"), "known routes still answer");

    let status = h.wait_ready().await;
    assert!(h.agrees());
    assert!(reachable(&h.snapshot(), "192.0.2.1"));
    assert_eq!((status.resyncs(), status.losses()), (2, 1));
    assert_eq!(kernel.connects(), 1, "an overrun keeps the connection");
}

/// Issue #184: `fib_table_flush` removes routes and names none of them.
#[tokio::test(start_paused = true)]
async fn flushed_routes_leave_with_the_dump_that_follows() {
    let (gone, kept) = (v4("192.0.2.0", 24, 0), v6("2001:db8::", 32, 1024));
    let kernel = FakeKernel::with(&[gone.clone(), kept]);
    let mut h = Harness::ready(&kernel).await;
    let _ = h.changes.borrow_and_update();
    let losses = h.status().losses();

    kernel.flush(&gone);
    h.wait_degraded(DegradedCause::RoutesFlushed).await;
    assert!(reachable(&h.snapshot(), "192.0.2.1"), "stale but flagged");
    h.wait_ready().await;
    assert!(h.agrees() && !reachable(&h.snapshot(), "192.0.2.1"));
    assert!(h.changes.has_changed().unwrap(), "signalled");
    assert_eq!(h.status().losses(), losses, "no notification was lost");
    assert_eq!(kernel.connects(), 1, "the connection is kept");
}

/// One failure can take many links down.
#[tokio::test(start_paused = true)]
async fn a_burst_of_flushes_costs_one_resync() {
    let kernel = FakeKernel::with(&universe());
    let mut h = Harness::ready(&kernel).await;
    let dumps = kernel.dumps();
    for r in &universe()[..FLUSHABLE] {
        kernel.flush(r);
        h.quiesce(Duration::from_millis(1)).await;
    }
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.dumps(), dumps + 2, "one per family");
}

/// The IPv4 half of the fresh snapshot is as old as its dump, so a flush during
/// the IPv6 dump spoils it as much as one during its own.
#[tokio::test(start_paused = true)]
async fn a_flush_after_a_dump_listed_the_route_forces_a_redump() {
    let route = v4("192.0.2.0", 24, 0);
    for ipv4_dumps_first in [0, 1] {
        let kernel = FakeKernel::with(std::slice::from_ref(&route));
        for _ in 0..ipv4_dumps_first {
            kernel.script(DumpAct::Normal);
        }
        kernel.script(DumpAct::FlushAfter(route.clone()));
        let mut h = Harness::start(&kernel);
        h.wait_degraded(DegradedCause::DumpInconsistent).await;
        h.wait_ready().await;
        assert!(h.agrees(), "flushed in dump {ipv4_dumps_first}");
    }
}

/// The same with the flush read while the dump is still running.
#[tokio::test(start_paused = true)]
async fn a_flush_read_during_a_dump_forces_a_redump() {
    let route = v4("192.0.2.0", 24, 0);
    let kernel = FakeKernel::with(std::slice::from_ref(&route));
    let (finish, gate) = oneshot::channel();
    kernel.script(DumpAct::ListThenGate(gate));
    let mut h = Harness::start(&kernel);
    h.quiesce(Duration::from_millis(1)).await;
    kernel.flush(&route);
    h.quiesce(Duration::from_millis(1)).await;
    finish.send(()).unwrap();
    h.wait_degraded(DegradedCause::DumpInconsistent).await;
    h.wait_ready().await;
    assert!(h.agrees());
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_overruns_costs_one_resync() {
    let routes = universe();
    let kernel = FakeKernel::with(&[]);
    let mut h = Harness::ready(&kernel).await;
    let dumps = kernel.dumps();

    // Three separate congestion episodes, each ended by the reader, all
    // within the first backoff delay.
    for r in &routes[..3] {
        kernel.lose_next(1);
        kernel.add(r); // dropped: ENOBUFS
        h.quiesce(Duration::from_millis(1)).await;
    }
    h.wait_degraded(DegradedCause::NotificationsLost).await;
    let status = h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.dumps() - dumps, 2, "a single resync (two dumps)");
    assert_eq!((status.resyncs(), status.losses()), (2, 3));
}

#[tokio::test(start_paused = true)]
async fn notifications_received_while_waiting_to_resync_are_applied() {
    let routes = universe();
    let kernel = FakeKernel::with(&[]);
    let mut h = Harness::ready(&kernel).await;
    let (gate, gated) = oneshot::channel();

    kernel.lose_next(1);
    kernel.add(&routes[0]); // dropped
    kernel.script(DumpAct::Gate(gated));
    h.wait_degraded(DegradedCause::NotificationsLost).await;
    kernel.add(&routes[3]); // delivered during the backoff wait
    h.quiesce(Duration::from_millis(1)).await;
    assert!(reachable(&h.snapshot(), "192.0.2.1"));
    assert!(!h.health().is_ready());
    gate.send(()).unwrap();
    h.wait_ready().await;
    assert!(h.agrees());
}

#[tokio::test(start_paused = true)]
async fn lookups_during_a_resync_answer_from_the_previous_snapshot() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..4]);
    let mut h = Harness::ready(&kernel).await;
    let before = h.snapshot();
    let (gate, gated) = oneshot::channel();
    kernel.script(DumpAct::Gate(gated));

    kernel.lose_next(1);
    kernel.del(&routes[3]); // dropped
    h.wait_degraded(DegradedCause::NotificationsLost).await;
    h.quiesce(Duration::from_secs(5)).await; // the resync is now blocked on the gate
    assert_eq!(h.snapshot(), before, "never empty or partial mid-resync");
    gate.send(()).unwrap();
    h.wait_ready().await;
    assert!(h.agrees());
    assert!(!reachable(&h.snapshot(), "192.0.2.1"));
}

// ── Connection loss ───────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn connection_termination_reconnects_and_resyncs() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..4]);
    let mut h = Harness::ready(&kernel).await;

    kernel.terminate();
    kernel.del(&routes[0]); // nobody is listening
    kernel.add(&routes[5]);
    let status = h.wait_degraded(DegradedCause::ConnectionLost).await;
    assert_eq!(status.losses(), 1);
    let status = h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.connects(), 2);
    assert_eq!((status.resyncs(), status.losses()), (2, 1));
}

#[tokio::test(start_paused = true)]
async fn reconnect_failures_back_off_exponentially_up_to_the_cap() {
    let kernel = FakeKernel::with(&universe()[..2]);
    let mut h = Harness::ready(&kernel).await;
    kernel.fail_connects(&[EMFILE; 9]);
    let lost_at = Instant::now();
    kernel.terminate();

    h.wait_for("ConnectFailed", |s| {
        matches!(
            s.health().degraded_cause(),
            Some(DegradedCause::ConnectFailed(f)) if f.errno() == Some(EMFILE)
        )
    })
    .await;
    h.wait_ready().await;
    assert!(h.agrees());

    let times = kernel.lock().connect_times.clone();
    assert_eq!(times.len(), 1 + 10, "initial + 9 failures + 1 success");
    let mut previous = lost_at;
    let gaps: Vec<u128> = times[1..]
        .iter()
        .map(|&t| {
            let gap = t - previous;
            previous = t;
            gap.as_millis()
        })
        .collect();
    assert_eq!(
        gaps,
        [10, 20, 40, 80, 160, 320, 640, 1000, 1000, 1000],
        "initial · 2ⁿ, capped at the maximum"
    );
}

#[tokio::test(start_paused = true)]
async fn the_first_connect_failure_is_returned_to_the_caller() {
    let kernel = FakeKernel::default();
    kernel.fail_connects(&[ENOMEM]);
    let (shared, _changes, status) = Shared::new();
    let err = supervise(FakeSource(kernel.clone()), shared, pacing(NO_CHECKS)).await;
    assert_eq!(err.raw_os_error(), Some(ENOMEM));
    assert!(matches!(
        status.borrow().health().degraded_cause(),
        Some(DegradedCause::ConnectFailed(f)) if f.errno() == Some(ENOMEM)
    ));
    assert_eq!(kernel.connects(), 1, "no retry");
}

// ── Dump failures ─────────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn a_failed_dump_degrades_and_retries_on_a_new_connection() {
    let kernel = FakeKernel::with(&universe());
    kernel.script(DumpAct::Fail(EBUSY));
    let mut h = Harness::start(&kernel);
    h.wait_for("DumpFailed", |s| {
        matches!(
            s.health().degraded_cause(),
            Some(DegradedCause::DumpFailed(f)) if f.errno() == Some(EBUSY)
        )
    })
    .await;
    assert_eq!(h.snapshot(), FibSnapshot::new(), "nothing installed");
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.connects(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_dump_cut_short_is_never_installed() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..4]);
    let mut h = Harness::ready(&kernel).await;
    let before = h.snapshot();
    let (gate, gated) = oneshot::channel();
    kernel.script(DumpAct::Truncate);
    kernel.script(DumpAct::Gate(gated));

    kernel.lose_next(1);
    kernel.add(&routes[4]); // dropped: triggers the resync
    h.wait_degraded(DegradedCause::ConnectionLost).await;
    assert_eq!(h.snapshot(), before, "the half dump was discarded");
    gate.send(()).unwrap();
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.connects(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_dump_is_installed_but_repeated() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..3]);
    kernel.script(DumpAct::FlagInterrupted);
    let mut h = Harness::start(&kernel);
    let status = h.wait_degraded(DegradedCause::DumpInconsistent).await;
    assert_eq!(status.resyncs(), 1, "the fresh snapshot is installed");
    assert!(h.agrees());
    let status = h.wait_ready().await;
    assert_eq!((status.resyncs(), status.losses()), (2, 0));
    assert_eq!(kernel.dumps(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_change_during_a_dump_of_that_family_forces_a_redump() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[4..6]);
    kernel.script(DumpAct::Normal);
    kernel.script(DumpAct::ChangeDuring(Change::Add(routes[6].clone())));
    let mut h = Harness::start(&kernel);
    h.wait_degraded(DegradedCause::DumpInconsistent).await;
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(h.status().resyncs(), 2);
}

/// `fib6_dump_table` restarts at the root after a tree change and skips the
/// number of routes already sent, so an unchanged route can go missing. The
/// only trace is the notification for the change; it must force a redump.
#[tokio::test(start_paused = true)]
async fn a_dump_that_skips_an_unchanged_route_is_caught_and_repeated() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[4..7]);
    kernel.script(DumpAct::Normal);
    kernel.script(DumpAct::SkipDuring(Change::Del(routes[4].clone())));
    let mut h = Harness::start(&kernel);
    h.wait_degraded(DegradedCause::DumpInconsistent).await;
    assert!(!h.agrees(), "the skipped route is missing, and flagged");
    h.wait_ready().await;
    assert!(h.agrees());
}

#[tokio::test(start_paused = true)]
async fn changes_to_the_other_family_during_a_dump_are_not_inconsistencies() {
    let routes = universe();
    let kernel = FakeKernel::with(&[routes[0].clone(), routes[4].clone()]);
    // An IPv6 change during the IPv4 dump: the IPv6 dump will show it.
    kernel.script(DumpAct::ChangeDuring(Change::Add(routes[5].clone())));
    // An IPv4 change during the IPv6 dump: newer than the IPv4 dump, so it
    // must be applied on top of it.
    kernel.script(DumpAct::ChangeDuring(Change::Add(routes[3].clone())));
    let mut h = Harness::start(&kernel);
    let status = h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(status.resyncs(), 1, "both dumps were clean");
}

#[tokio::test(start_paused = true)]
async fn an_overrun_during_a_dump_abandons_the_attempt() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..2]);
    kernel.script(DumpAct::OverrunDuring(Change::Add(routes[3].clone())));
    let mut h = Harness::start(&kernel);
    let status = h.wait_degraded(DegradedCause::NotificationsLost).await;
    assert_eq!(
        (status.resyncs(), status.losses()),
        (0, 1),
        "nothing installed"
    );
    assert_eq!(kernel.dumps(), 1, "the IPv6 dump is not even attempted");
    h.wait_ready().await;
    assert!(h.agrees());
}

// ── Dumps that never finish (PR #125 review) ─────────────────────────────────
//
// `netlink_dump` returns -ENOBUFS when it cannot allocate or charge its next
// chunk and leaves `cb_running` set; `netlink_recvmsg` reports that through
// `sk_err` (an overrun for netlink-proto) and retries the dump only after it
// has received a queued message. A new dump on that socket gets `EBUSY`
// (`__netlink_dump_start`).

#[tokio::test(start_paused = true)]
async fn an_overrun_while_a_dump_is_pending_abandons_it_and_reconnects() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..2]);
    let (_gate, gated) = oneshot::channel::<()>(); // never released
    kernel.script(DumpAct::Gate(gated));
    let mut h = Harness::start(&kernel);
    h.quiesce(Duration::from_millis(1)).await;
    assert_eq!(h.health(), SnapshotHealth::Starting, "the dump is pending");

    kernel.lose_next(1);
    kernel.add(&routes[3]); // dropped: the overrun arrives while the dump waits
    let status = h.wait_degraded(DegradedCause::NotificationsLost).await;
    assert_eq!((status.losses(), status.resyncs()), (1, 0));
    let status = h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(status.resyncs(), 1);
    assert_eq!(kernel.connects(), 2, "the busy socket is replaced");
    assert_eq!(
        kernel.dumps(),
        1 + 2,
        "no dump is attempted on the busy socket"
    );
}

#[tokio::test(start_paused = true)]
async fn a_dump_that_never_finishes_hits_its_deadline_and_reconnects() {
    let kernel = FakeKernel::with(&universe());
    kernel.script(DumpAct::Stall);
    let started = Instant::now();
    let mut h = Harness::start(&kernel);
    h.wait_degraded(DegradedCause::DumpStalled).await;
    assert_eq!(started.elapsed(), DUMP_TIMEOUT, "exactly the deadline");
    assert_eq!(h.status().resyncs(), 0);
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.connects(), 2);
}

#[tokio::test(start_paused = true)]
async fn notifications_read_during_a_dump_are_applied_and_replayed() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..1]);
    let mut h = Harness::ready(&kernel).await;
    let (gate, gated) = oneshot::channel();

    kernel.lose_next(1);
    kernel.add(&routes[1]); // dropped: starts a resync
    kernel.script(DumpAct::Gate(gated));
    h.wait_degraded(DegradedCause::NotificationsLost).await;
    h.quiesce(Duration::from_secs(1)).await; // the IPv4 dump is now pending
    kernel.add(&routes[4]); // an IPv6 change while the IPv4 dump runs
    h.quiesce(Duration::from_millis(1)).await;
    assert!(
        reachable(&h.snapshot(), "2001:db8::1"),
        "applied to the live snapshot at once"
    );
    gate.send(()).unwrap();
    h.wait_ready().await;
    assert!(h.agrees());
}

// ── A busy notification channel (PR #125 re-review) ──────────────────────────
//
// tokio's `select!` with `biased;` polls branches in order, so a branch that
// is always ready starves the ones after it ("Fairness" in the tokio docs).
// The dump and its deadline must not depend on the notification queue
// running dry.

/// An IPv6 notification that changes nothing (the route is absent).
fn no_op_v6() -> Change {
    Change::Del(v6("fd99::", 64, 1))
}

/// An IPv4 notification that changes nothing.
fn no_op_v4() -> Change {
    Change::Del(v4("10.99.0.0", 16, 1))
}

/// Real time: the flood never yields, so paused time could not move. Each
/// notification blocks for 1 ms; 1000 of them outlast a 50 ms deadline
/// twenty times over. Checked only before the flood would have run out.
#[tokio::test]
async fn a_busy_channel_cannot_hold_back_the_dump_deadline() {
    let kernel = FakeKernel::with(&universe());
    kernel.script(DumpAct::Stall);
    kernel.flood(1_000, &no_op_v6(), Duration::from_millis(1));
    let (shared, _changes, mut status) = Shared::new();
    let pacing = Pacing {
        check_interval: CheckInterval::new(NO_CHECKS).unwrap(),
        backoff: backoff(),
        dump_timeout: DumpTimeout::new(Duration::from_millis(50)).unwrap(),
    };
    let started = std::time::Instant::now();
    let task = tokio::spawn(supervise(FakeSource(kernel.clone()), shared, pacing));
    status
        .wait_for(|s| s.health().degraded_cause() == Some(DegradedCause::DumpStalled))
        .await
        .unwrap();
    let waited = started.elapsed();
    task.abort();
    assert!(
        waited < Duration::from_millis(500),
        "the 50 ms deadline fired after {waited:?}"
    );
    assert!(
        kernel.lock().flood.len() > 400,
        "the flood was not drained first"
    );
}

/// The channel is outside tokio's cooperative budget, so the supervisor
/// must yield on its own while draining a busy one, or every other task on
/// its thread waits for the queue to run dry.
#[tokio::test]
async fn a_busy_channel_does_not_monopolize_the_thread() {
    let kernel = FakeKernel::with(&universe());
    let (_gate, gated) = oneshot::channel::<()>(); // the dump stays pending
    kernel.script(DumpAct::Gate(gated));
    kernel.flood(1_000, &no_op_v6(), Duration::ZERO);
    let (shared, _changes, _status) = Shared::new();
    let task = tokio::spawn(supervise(
        FakeSource(kernel.clone()),
        shared,
        pacing(NO_CHECKS),
    ));
    // Runs as soon as the supervisor yields after requesting its dump.
    let observer = {
        let kernel = kernel.clone();
        tokio::spawn(async move {
            while kernel.dumps() == 0 {
                tokio::task::yield_now().await;
            }
            kernel.lock().flood.len()
        })
    };
    let left = observer.await.unwrap();
    task.abort();
    assert!(left > 0, "another task ran only once the flood was drained");
}

#[tokio::test(start_paused = true)]
async fn a_busy_channel_cannot_hold_back_a_finished_dump() {
    let kernel = FakeKernel::with(&universe());
    // Always ready through `next`: only a dump polled ahead of the channel
    // is taken before these run out.
    kernel.flood(5_000, &no_op_v6(), Duration::ZERO);
    let mut h = Harness::start(&kernel);
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(
        kernel.lock().flood_left_at_v6_dump,
        Some(5_000),
        "the finished IPv4 dump was taken before any queued notification"
    );
}

/// IPv4 changes that raced the IPv4 dump, queued behind more IPv6 ones than
/// one drain reads: if a capped drain counted as complete they would be read
/// during the IPv6 dump, look newer than the IPv4 dump, and never mark it
/// inconsistent.
#[tokio::test(start_paused = true)]
async fn a_drain_that_hits_its_cap_is_not_trusted() {
    let kernel = FakeKernel::with(&universe());
    let mut queued = vec![no_op_v6(); DRAIN_LIMIT];
    queued.extend(std::iter::repeat_n(no_op_v4(), 10));
    kernel.script(DumpAct::FloodDuring(queued));
    let mut h = Harness::start(&kernel);
    let status = h.wait_degraded(DegradedCause::DumpInconsistent).await;
    assert_eq!(status.resyncs(), 1, "installed, but not trusted");
    h.wait_ready().await;
    assert!(h.agrees());
}

// ── Re-reading IPv6 sibling sets ──────────────────────────────────────────────
//
// A dump describes an IPv6 ECMP set through its first sibling only, so the
// others carry an inferred protocol; after the head's delete the kernel
// describes the next sibling (see the module docs). The fake kernel does not
// model that: each re-read's answer is scripted as the kernel would give it.

const RTPROT_STATIC: u8 = 4;

/// A leg of the ECMP set for `prefix` on device `oif`, with its protocol
/// reported or inferred.
fn leg(prefix: &str, gateway: &str, oif: u32, protocol: u8, inferred: bool) -> KernelRouteV6 {
    KernelRouteV6 {
        protocol,
        protocol_inferred: inferred,
        next_hop: NextHopV6::Path(crate::fib::NextHopPath {
            gateway: Some(gateway.parse().unwrap()),
            oif: NonZeroU32::new(oif),
            onlink: false,
        }),
        ..crate::fib::tests::r6(prefix, 48, 10)
    }
}

/// A dumped pair: the described head and a sibling inferred to share its
/// protocol.
fn dumped_pair(prefix: &str, oif: u32, head: u8) -> (KernelRouteV6, KernelRouteV6) {
    (
        leg(prefix, "fe80::1", oif, head, false),
        leg(prefix, "fe80::2", oif, head, true),
    )
}

/// A kernel holding `routes`, and a supervisor that has them. They are added
/// after the first dump, as notifications that carry each route as given,
/// inferred protocol included: the fake's dump lists only tracked routes
/// (`RouteMirror::iter`), and a BGP route is not tracked.
async fn with_sets(routes: &[&KernelRouteV6]) -> (FakeKernel, Harness) {
    let kernel = FakeKernel::default();
    let h = Harness::ready(&kernel).await;
    for r in routes {
        assert!(kernel.add(&Route::V6((*r).clone())));
    }
    h.quiesce(Duration::from_millis(1)).await;
    assert_eq!(kernel.rereads(), []);
    (kernel, h)
}

fn metric(h: &Harness, addr: &str) -> Option<u32> {
    h.snapshot().igp_metric_v6(addr.parse().unwrap())
}

fn filter(oif: u32) -> RereadFilter {
    RereadFilter {
        table: crate::fib::TableId::MAIN,
        oif: NonZeroU32::new(oif),
    }
}

#[tokio::test(start_paused = true)]
async fn deleting_a_bgp_head_rereads_the_set_and_signals_the_static_path() {
    // Deleting the BGP route changes no tracked route; the re-read does.
    let (head, sibling) = dumped_pair("2001:db8:56::", 2, RTPROT_BGP);
    let (kernel, mut h) = with_sets(&[&head, &sibling]).await;
    assert_eq!(metric(&h, "2001:db8:56::1"), None, "inferred BGP");

    let lone_static = KernelRouteV6 {
        protocol: RTPROT_STATIC,
        protocol_inferred: false,
        ..sibling.clone()
    };
    kernel.script_reread(RereadAct::Answer(vec![vec![lone_static]]));
    h.changes.mark_unchanged();
    kernel.del(&Route::V6(head));
    h.quiesce(Duration::from_millis(1)).await;

    assert_eq!(
        kernel.rereads(),
        [(filter(2), HashSet::from([sibling.slot]))]
    );
    assert_eq!(metric(&h, "2001:db8:56::1"), Some(10));
    assert!(h.changes.has_changed().unwrap(), "watchers learn of it");
    assert!(h.health().is_ready());
    assert_eq!(h.status().resyncs(), 1, "a re-read is not a resync");
}

#[tokio::test(start_paused = true)]
async fn deleting_a_static_head_rereads_the_set_and_drops_the_bgp_path() {
    let (head, sibling) = dumped_pair("2001:db8:56::", 2, RTPROT_STATIC);
    let (kernel, h) = with_sets(&[&head, &sibling]).await;
    let lone_bgp = KernelRouteV6 {
        protocol: RTPROT_BGP,
        protocol_inferred: false,
        ..sibling
    };
    kernel.script_reread(RereadAct::Answer(vec![vec![lone_bgp]]));
    kernel.del(&Route::V6(head));
    h.quiesce(Duration::from_millis(1)).await;
    assert_eq!(metric(&h, "2001:db8:56::1"), None, "only BGP is left");
    assert_eq!(kernel.rereads().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn deletes_already_received_cost_one_reread_per_table_and_device() {
    let (head_a, leg_a) = dumped_pair("2001:db8:a::", 2, RTPROT_BGP);
    let (head_b, leg_b) = dumped_pair("2001:db8:b::", 2, RTPROT_BGP);
    let (head_c, leg_c) = dumped_pair("2001:db8:c::", 3, RTPROT_BGP);
    let (lone_d, _) = dumped_pair("2001:db8:d::", 2, RTPROT_STATIC);
    let (kernel, h) =
        with_sets(&[&head_a, &leg_a, &head_b, &leg_b, &head_c, &leg_c, &lone_d]).await;

    // All received before the supervisor runs again. The last leaves no set
    // to re-read: a lone route is described in full.
    for r in [&head_a, &head_b, &head_c, &lone_d] {
        kernel.del(&Route::V6(r.clone()));
    }
    h.quiesce(Duration::from_millis(1)).await;

    let rereads: HashMap<_, _> = kernel.rereads().into_iter().collect();
    assert_eq!(
        rereads,
        HashMap::from([
            (filter(2), HashSet::from([head_a.slot, head_b.slot])),
            (filter(3), HashSet::from([head_c.slot])),
        ])
    );
    assert_eq!(kernel.rereads().len(), 2, "one read per group");
}

#[tokio::test(start_paused = true)]
async fn a_delete_leaving_a_known_head_is_not_reread() {
    // Deleting the inferred sibling leaves the described head.
    let (head, sibling) = dumped_pair("2001:db8:56::", 2, RTPROT_STATIC);
    let (kernel, h) = with_sets(&[&head, &sibling]).await;
    kernel.del(&Route::V6(sibling));
    h.quiesce(Duration::from_millis(1)).await;
    assert_eq!(kernel.rereads(), []);
    assert!(h.agrees());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_or_failed_reread_keeps_the_inference_and_the_feed_moving() {
    let (a, a2) = dumped_pair("2001:db8:a::", 2, RTPROT_STATIC);
    let (b, b2) = dumped_pair("2001:db8:b::", 2, RTPROT_STATIC);
    let (kernel, h) = with_sets(&[&a, &a2, &b, &b2]).await;
    let later = v4("192.0.2.0", 24, 0);

    kernel.script_reread(RereadAct::Stall);
    kernel.del(&Route::V6(a));
    h.quiesce(Duration::from_millis(1)).await;
    kernel.add(&later); // waits in the feed while the read stalls
    h.quiesce(DUMP_TIMEOUT).await;
    let s = h.snapshot();
    assert!(
        reachable(&s, "192.0.2.1"),
        "applied once the read is dropped"
    );
    assert_eq!(
        s.igp_metric_v6("2001:db8:a::1".parse().unwrap()),
        Some(10),
        "still inferred static"
    );

    kernel.script_reread(RereadAct::Fail(ENOMEM));
    kernel.del(&Route::V6(b));
    h.quiesce(Duration::from_millis(1)).await;
    assert_eq!(
        metric(&h, "2001:db8:b::1"),
        Some(10),
        "still inferred static"
    );
    assert_eq!(kernel.rereads().len(), 2);
    assert!(h.health().is_ready(), "a failed re-read is not a loss");
    assert_eq!((h.status().resyncs(), h.status().losses()), (1, 0));
    assert_eq!(kernel.connects(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_overrun_met_while_reading_ahead_leaves_the_set_to_the_resync() {
    let (head, sibling) = dumped_pair("2001:db8:56::", 2, RTPROT_BGP);
    let (kernel, mut h) = with_sets(&[&head, &sibling]).await;
    kernel.del(&Route::V6(head));
    kernel.lose_next(1);
    kernel.add(&v4("192.0.2.0", 24, 0)); // dropped: ENOBUFS
    h.wait_degraded(DegradedCause::NotificationsLost).await;
    let status = h.wait_ready().await;
    assert_eq!(kernel.rereads(), [], "the resync dumps every set");
    assert_eq!((status.resyncs(), status.losses()), (2, 1));
    assert!(h.snapshot().same_tracked(&kernel.truth()));
}

// ── Checks while ready ────────────────────────────────────────────────────────

const CHECK: Duration = Duration::from_secs(60);

/// Neither a loss nor a flush is reported, so only a check can find it.
#[tokio::test(start_paused = true)]
async fn a_divergence_nothing_reported_is_found_and_repaired() {
    let held = [
        v4("10.0.0.0", 8, 100),
        v6("2001:db8::", 32, 1024),
        own4("10.0.0.1"),
        own6("2001:db8::1"),
    ];
    let new = [v4("192.0.2.0", 24, 0), v6("fd00::", 8, 1)];
    let missed: Vec<Change> = held.iter().cloned().map(Change::Del).collect();
    let missed = missed.into_iter().chain(new.map(Change::Add));
    for change in missed {
        let kernel = FakeKernel::with(&held);
        let mut h = Harness::checked(&kernel).await;
        kernel.lock().change_silently(&change);
        h.quiesce(CHECK / 2).await;
        assert!(
            h.health().is_ready() && !h.agrees(),
            "{change:?}: a control"
        );

        let status = h
            .wait_for("Diverged", |s| {
                matches!(
                    s.health().degraded_cause(),
                    Some(DegradedCause::Diverged(_))
                )
            })
            .await;
        let Some(DegradedCause::Diverged(found)) = status.health().degraded_cause() else {
            unreachable!();
        };
        let (addr, len) = match change.route() {
            Route::V4(r) | Route::Own4(r) => (r.slot.dst.addr().into(), r.slot.dst.prefix_len()),
            Route::V6(r) | Route::Own6(r) => (r.slot.dst.addr().into(), r.slot.dst.prefix_len()),
        };
        assert_eq!((found.entries, found.example), (1, (addr, len)));

        let status = h.wait_ready().await;
        assert!(h.agrees(), "{change:?}");
        assert_eq!((status.resyncs(), status.losses()), (2, 0), "{change:?}");
        assert_eq!(status.checks().diverged, 1, "{change:?}");
        assert!(h.changes.has_changed().unwrap(), "{change:?}: signalled");
        assert_eq!(kernel.connects(), 1, "{change:?}: the connection is kept");
        // Nothing is left to find.
        h.quiesce(CHECK * 10).await;
        assert_eq!(h.checks()[1..], [1, 0, 0], "{change:?}");
    }
}

/// Linux 6.16 and later: the route was deleted and then added again, but the
/// notifications arrived the other way round.
#[tokio::test(start_paused = true)]
async fn notifications_in_the_wrong_order_are_repaired() {
    let route = v6("2001:db8::", 32, 1024);
    let kernel = FakeKernel::with(std::slice::from_ref(&route));
    let h = Harness::checked(&kernel).await;
    for change in [Change::Add(route.clone()), Change::Del(route)] {
        kernel.lock().notify(&Notification::Route(change));
    }
    h.quiesce(Duration::from_millis(1)).await;
    assert!(h.health().is_ready());
    assert!(!reachable(&h.snapshot(), "2001:db8::1"), "lost, and unseen");
    h.quiesce(CHECK * 3).await;
    assert!(h.agrees() && h.health().is_ready());
    assert_eq!(h.status().checks().diverged, 1);
}

#[tokio::test(start_paused = true)]
async fn an_undisturbed_snapshot_is_checked_one_family_at_a_time() {
    let kernel = FakeKernel::with(&universe());
    let h = Harness::checked(&kernel).await;
    let start = Instant::now();
    h.quiesce(CHECK * 4 + CHECK / 2).await;
    assert_eq!(h.checks(), [4, 0, 0, 0]);
    assert_eq!(h.status().resyncs(), 1);
    assert!(!h.changes.has_changed().unwrap(), "nothing changed");
    let k = kernel.lock();
    assert_eq!(
        k.dumped[2..],
        [Family::V4, Family::V6, Family::V4, Family::V6]
    );
    let at: Vec<u64> = k.dump_times[2..]
        .iter()
        .map(|t| (*t - start).as_secs())
        .collect();
    assert_eq!(at, [60, 120, 180, 240]);
}

/// A dump that takes 3 s is not repeated for 100 times as long.
#[tokio::test(start_paused = true)]
async fn a_slow_check_puts_off_the_next() {
    let kernel = FakeKernel::with(&universe());
    let h = Harness::checked(&kernel).await;
    let (finish, gate) = oneshot::channel();
    kernel.script(DumpAct::Gate(gate));
    h.quiesce(CHECK + Duration::from_secs(3)).await;
    finish.send(()).unwrap();
    h.quiesce(Duration::from_secs(290)).await;
    assert_eq!(kernel.dumps(), 3);
    h.quiesce(Duration::from_secs(20)).await;
    assert_eq!(kernel.dumps(), 4);
}

/// A dump shows a change before its notification is sent.
#[tokio::test(start_paused = true)]
async fn a_change_a_dump_shows_before_its_notification_is_no_divergence() {
    let kernel = FakeKernel::with(&universe()[..3]);
    let h = Harness::checked(&kernel).await;
    let late = Change::Add(v4("192.0.2.0", 24, 0));
    kernel.script(DumpAct::NotifyLate(late, CONFIRM_DELAY / 2));
    h.quiesce(CHECK + CONFIRM_DELAY / 4).await;
    assert!(!h.agrees(), "a control: the dump differed");
    h.quiesce(CHECK / 2).await;
    assert!(h.agrees());
    assert_eq!((h.checks(), h.status().resyncs()), ([1, 0, 0, 0], 1));

    // The same around both dumps of one check.
    for net in ["198.51.100.0", "203.0.113.0"] {
        let late = Change::Add(v4(net, 24, 0));
        kernel.script(DumpAct::NotifyLate(late, CONFIRM_DELAY / 2));
    }
    kernel.lock().dump_script.push_front(DumpAct::Normal); // IPv6's turn
    h.quiesce(CHECK * 2 + CHECK / 4).await;
    assert!(h.agrees());
    assert_eq!((h.checks(), h.status().resyncs()), ([2, 0, 1, 0], 1));
}

/// The table changes while it is dumped: the dump may skip routes, so what it
/// lacks says nothing.
#[tokio::test(start_paused = true)]
async fn a_check_during_changes_raises_no_alarm() {
    let routes = universe();
    let kernel = FakeKernel::with(&routes[..3]);
    let h = Harness::checked(&kernel).await;
    kernel.script(DumpAct::SkipDuring(Change::Add(routes[3].clone())));
    h.quiesce(CHECK * 3 / 2).await;
    assert_eq!((h.checks(), h.status().resyncs()), ([0, 0, 1, 0], 1));
    assert!(h.health().is_ready() && h.agrees());

    // One that skips nothing still shows agreement.
    kernel.script(DumpAct::Normal);
    kernel.script(DumpAct::ChangeDuring(Change::Del(routes[3].clone())));
    h.quiesce(CHECK * 2).await;
    assert_eq!(h.checks(), [2, 0, 1, 0]);
}

/// `NLM_F_DUMP_INTR` on a check: a real difference waits for a dump without.
#[tokio::test(start_paused = true)]
async fn an_interrupted_check_proves_no_divergence() {
    let kernel = FakeKernel::with(&universe()[..3]);
    let h = Harness::checked(&kernel).await;
    let silent = Change::Add(v4("192.0.2.0", 24, 0));
    kernel.lock().change_silently(&silent);
    kernel.script(DumpAct::FlagInterrupted);
    h.quiesce(CHECK * 5 / 2).await;
    assert_eq!(h.checks(), [1, 0, 1, 0]);
    assert!(h.health().is_ready() && !h.agrees());
    h.quiesce(CHECK).await;
    assert_eq!(h.checks(), [1, 1, 1, 0]);
    assert!(h.agrees());
}

/// The kernel refuses the dump. Nothing was missed, so nothing is stale.
#[tokio::test(start_paused = true)]
async fn a_refused_check_leaves_the_snapshot_ready() {
    let kernel = FakeKernel::with(&universe());
    let h = Harness::checked(&kernel).await;
    kernel.script(DumpAct::Fail(ENOMEM));
    h.quiesce(CHECK * 3 / 2).await;
    assert_eq!((h.checks(), kernel.connects()), ([0, 0, 0, 1], 1));
    assert_eq!(h.status().resyncs(), 1, "never degraded");
    h.quiesce(CHECK * 2).await;
    assert_eq!(h.checks(), [2, 0, 0, 1], "and checking goes on");
}

/// Half a dump looks like many missing routes.
#[tokio::test(start_paused = true)]
async fn a_check_cut_short_is_a_lost_connection_not_a_divergence() {
    for (act, cause, losses) in [
        (DumpAct::Truncate, DegradedCause::ConnectionLost, 1),
        (DumpAct::Stall, DegradedCause::DumpStalled, 0),
        (
            DumpAct::OverrunDuring(Change::Add(v4("192.0.2.0", 24, 0))),
            DegradedCause::NotificationsLost,
            1,
        ),
    ] {
        let kernel = FakeKernel::with(&universe()[..3]);
        let mut h = Harness::checked(&kernel).await;
        kernel.script(act);
        let status = h.wait_degraded(cause).await;
        assert_eq!(status.losses(), losses, "{cause}");
        assert_eq!(h.checks(), [0, 0, 0, 1], "{cause}");
        h.wait_ready().await;
        assert!(h.agrees(), "{cause}");
    }
}

/// The dump a flush interrupts is read to its end: abandoned, it would make
/// the kernel refuse the next one on this socket.
#[tokio::test(start_paused = true)]
async fn a_flush_during_a_check_resynchronizes_on_the_same_connection() {
    let route = v4("192.0.2.0", 24, 0);
    let kernel = FakeKernel::with(std::slice::from_ref(&route));
    let mut h = Harness::checked(&kernel).await;
    let (finish, gate) = oneshot::channel();
    kernel.script(DumpAct::ListThenGate(gate));
    h.quiesce(CHECK + Duration::from_millis(1)).await;
    kernel.flush(&route);
    h.quiesce(Duration::from_millis(1)).await;
    let cause = h.health().degraded_cause();
    assert_eq!(cause, Some(DegradedCause::RoutesFlushed), "said at once");
    finish.send(()).unwrap();
    h.wait_ready().await;
    assert!(h.agrees());
    assert_eq!(kernel.connects(), 1);
}

/// Losses again and again, and a check due all the time.
#[tokio::test(start_paused = true)]
async fn repeated_losses_between_checks_are_each_recovered() {
    let kernel = FakeKernel::with(&universe()[..3]);
    let mut h = Harness::checked(&kernel).await;
    for round in 1..=20 {
        kernel.lose_next(1);
        kernel.change(&toggle(&kernel, 3));
        h.wait_degraded(DegradedCause::NotificationsLost).await;
        h.wait_ready().await;
        assert!(h.agrees(), "round {round}");
        assert_eq!(h.status().losses(), round);
        h.quiesce(CHECK * 3 / 2).await;
    }
    assert_eq!(h.checks(), [20, 0, 0, 0]);
}

/// A delete that arrives during a check still has its sibling set re-read.
#[tokio::test(start_paused = true)]
async fn a_delete_during_a_check_rereads_its_set() {
    let (head, sibling) = dumped_pair("2001:db8:5::", 5, RTPROT_BGP);
    let kernel = FakeKernel::default();
    let h = Harness::checked(&kernel).await;
    kernel.add(&Route::V6(head.clone()));
    kernel.add(&Route::V6(sibling.clone()));
    kernel.script(DumpAct::Normal); // IPv4's turn
    kernel.script(DumpAct::ChangeDuring(Change::Del(Route::V6(head))));
    let described = KernelRouteV6 {
        protocol: RTPROT_STATIC,
        protocol_inferred: false,
        ..sibling.clone()
    };
    kernel.script_reread(RereadAct::Answer(vec![vec![described]]));
    h.quiesce(CHECK * 5 / 2).await;
    assert_eq!(
        kernel.rereads(),
        [(filter(5), HashSet::from([sibling.slot]))]
    );
    assert_eq!(metric(&h, "2001:db8:5::1"), Some(10));
}

/// A queue that is never empty does not put the check off.
#[tokio::test(start_paused = true)]
async fn a_busy_channel_cannot_hold_back_a_check() {
    let kernel = FakeKernel::with(&universe()[..3]);
    let mut h = Harness::start_checking(&kernel, Duration::from_millis(5));
    h.wait_ready().await;
    assert_eq!(h.checks(), [0; 4]);
    tokio::time::resume();
    kernel.flood(400, &no_op_v6(), Duration::from_millis(1));
    kernel.add(&universe()[3]); // wakes the feed
    h.wait_for("a check", |s| s.checks().matched > 0).await;
    let left = kernel.lock().flood.len();
    assert!(left > 0, "checked only once the flood was over");
}

// ── Pacing ────────────────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn losses_right_after_recovery_escalate_and_a_quiet_period_resets() {
    let routes = universe();
    let kernel = FakeKernel::with(&[]);
    let mut h = Harness::ready(&kernel).await;

    let mut waits = Vec::new();
    for r in &routes[..4] {
        let dumps = kernel.dumps();
        let lost_at = Instant::now();
        kernel.lose_next(1);
        kernel.add(r);
        h.wait_degraded(DegradedCause::NotificationsLost).await;
        h.wait_ready().await;
        waits.push((kernel.lock().dump_times[dumps] - lost_at).as_millis());
    }
    assert_eq!(waits, [10, 20, 40, 80], "back-to-back losses back off");

    // Ready for longer than the cap: the next loss starts over.
    h.quiesce(Duration::from_secs(2)).await;
    let dumps = kernel.dumps();
    let lost_at = Instant::now();
    kernel.lose_next(1);
    kernel.add(&routes[4]);
    h.wait_degraded(DegradedCause::NotificationsLost).await;
    h.wait_ready().await;
    assert_eq!((kernel.lock().dump_times[dumps] - lost_at).as_millis(), 10);
    assert!(h.agrees());
}

// ── Model check ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum Op {
    /// Toggle a route of the universe (add if absent, else delete).
    Toggle(usize),
    /// Drop the next `n` notifications.
    Lose(usize),
    /// Flush an IPv4 route of the universe, present or not.
    Flush(usize),
    Terminate,
    FailConnects(usize),
    Dump(Fault),
    /// Let `n` ms of virtual time pass.
    Wait(u64),
}

#[derive(Debug, Clone)]
enum Fault {
    Fail,
    Truncate,
    Interrupted,
    ChangeDuring(usize),
    SkipDuring(usize),
    OverrunDuring(usize),
    FlushAfter(usize),
    Stall,
}

/// The IPv4 routes of the universe that a flush can remove.
const FLUSHABLE: usize = 4;

fn toggle(kernel: &FakeKernel, i: usize) -> Change {
    let r = universe()[i].clone();
    let present = match &r {
        Route::V4(x) => kernel.lock().truth.v4.contains(x),
        Route::V6(x) => kernel.lock().truth.v6.contains(x),
        Route::Own4(x) => kernel.lock().truth.local_v4.contains(x),
        Route::Own6(x) => kernel.lock().truth.local_v6.contains(x),
    };
    if present {
        Change::Del(r)
    } else {
        Change::Add(r)
    }
}

fn fault() -> impl Strategy<Value = Fault> {
    let n = universe().len();
    prop_oneof![
        Just(Fault::Fail),
        Just(Fault::Truncate),
        Just(Fault::Interrupted),
        (0..n).prop_map(Fault::ChangeDuring),
        (0..n).prop_map(Fault::SkipDuring),
        (0..n).prop_map(Fault::OverrunDuring),
        (0..FLUSHABLE).prop_map(Fault::FlushAfter),
        Just(Fault::Stall),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let n = universe().len();
    prop_oneof![
        6 => (0..n).prop_map(Op::Toggle),
        2 => (1..4usize).prop_map(Op::Lose),
        2 => (0..FLUSHABLE).prop_map(Op::Flush),
        1 => Just(Op::Terminate),
        1 => (1..4usize).prop_map(Op::FailConnects),
        2 => fault().prop_map(Op::Dump),
        3 => (0..200u64).prop_map(Op::Wait),
    ]
}

/// At a quiescent point every delivered notification has been applied, so
/// `Ready` must mean the snapshot equals the kernel's table.
fn check_ready_means_agreement(h: &Harness, step: &str) {
    if h.health().is_ready() {
        assert!(
            h.agrees(),
            "Ready but the snapshot differs from the kernel after {step}"
        );
    }
}

/// The generation a Loc-RIB relies on (#421): a snapshot whose lookups can
/// answer differently has a higher generation, and a higher generation has
/// been signalled on the change channel.
fn check_generation(h: &mut Harness, seen: &FibSnapshot, step: &str) -> FibSnapshot {
    let now = h.snapshot();
    assert!(
        now.generation() >= seen.generation(),
        "generation fell after {step}"
    );
    if !now.same_tracked(seen) {
        assert!(
            now.generation() > seen.generation(),
            "tracked routes changed at generation {} after {step}",
            now.generation()
        );
    }
    if now.generation() > seen.generation() {
        assert!(
            h.changes.has_changed().unwrap(),
            "generation raised without a change signal after {step}"
        );
    }
    let _ = h.changes.borrow_and_update();
    now
}

/// A check interval short enough that checks run among the model's steps.
const MODEL_CHECK: Duration = Duration::from_millis(40);

async fn run_model(initial: Vec<usize>, ops: Vec<Op>) {
    let routes = universe();
    let kernel = FakeKernel::with(
        &initial
            .iter()
            .map(|&i| routes[i].clone())
            .collect::<Vec<_>>(),
    );
    let mut h = Harness::start_checking(&kernel, MODEL_CHECK);
    h.wait_ready().await;
    let _ = h.changes.borrow_and_update();
    let mut seen = h.snapshot();
    for (step, op) in ops.iter().enumerate() {
        match op {
            Op::Toggle(i) => {
                kernel.change(&toggle(&kernel, *i));
            }
            Op::Lose(n) => kernel.lose_next(*n),
            Op::Flush(i) => kernel.flush(&routes[*i]),
            Op::Terminate => kernel.terminate(),
            Op::FailConnects(n) => kernel.fail_connects(&vec![EMFILE; *n]),
            Op::Dump(fault) => kernel.script(fault_act(&kernel, fault)),
            Op::Wait(ms) => h.quiesce(Duration::from_millis(*ms)).await,
        }
        h.quiesce(Duration::from_millis(1)).await;
        check_ready_means_agreement(&h, &format!("step {step} ({op:?})"));
        seen = check_generation(&mut h, &seen, &format!("step {step} ({op:?})"));
    }

    // Faults are finite, so the supervisor must converge. A scripted fault
    // only fires on a dump, and a dump only happens after a loss, so force
    // one to flush any leftover script entries.
    for _ in 0..16 {
        if kernel.lock().dump_script.is_empty() && kernel.lock().connect_failures.is_empty() {
            break;
        }
        kernel.terminate();
        h.quiesce(Duration::from_secs(60)).await;
    }
    h.wait_ready().await;
    assert!(
        h.agrees(),
        "after recovery the snapshot equals a fresh dump"
    );
    // Every change was notified, reported lost, or announced as a flush.
    assert_eq!(h.status().checks().diverged, 0, "a false alarm");
}

/// Changes, every one notified or not as `silent` says, with faults in the
/// dumps: the checks bring the snapshot back to the kernel's table.
async fn run_silent_model(ops: Vec<(usize, bool, Option<Fault>)>) {
    let kernel = FakeKernel::with(&universe()[..5]);
    let mut h = Harness::start_checking(&kernel, MODEL_CHECK);
    h.wait_ready().await;
    for (i, silent, fault) in ops {
        if let Some(fault) = fault {
            kernel.script(fault_act(&kernel, &fault));
        }
        let change = toggle(&kernel, i);
        if silent {
            kernel.lock().change_silently(&change);
        } else {
            kernel.change(&change);
        }
        h.quiesce(Duration::from_millis(300)).await;
    }
    // Both families, each with its second dump, and as many again for what
    // the last faults spoilt.
    h.quiesce(Duration::from_secs(60)).await;
    h.wait_ready().await;
    assert!(h.agrees(), "checks: {:?}", h.status().checks());
    assert_eq!(h.status().health().degraded_cause(), None);
}

fn fault_act(kernel: &FakeKernel, fault: &Fault) -> DumpAct {
    match fault {
        Fault::Fail => DumpAct::Fail(EBUSY),
        Fault::Truncate => DumpAct::Truncate,
        Fault::Interrupted => DumpAct::FlagInterrupted,
        Fault::ChangeDuring(i) => DumpAct::ChangeDuring(toggle(kernel, *i)),
        Fault::SkipDuring(i) => DumpAct::SkipDuring(toggle(kernel, *i)),
        Fault::OverrunDuring(i) => DumpAct::OverrunDuring(toggle(kernel, *i)),
        Fault::FlushAfter(i) => DumpAct::FlushAfter(universe()[*i].clone()),
        Fault::Stall => DumpAct::Stall,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Any sequence of route changes and faults: whenever the supervisor
    /// says Ready the snapshot equals the kernel's table, and once the faults
    /// stop it always gets back to Ready.
    #[test]
    fn any_history_of_changes_and_faults_converges_to_the_kernel_table(
        initial in proptest::sample::subsequence((0..universe().len()).collect::<Vec<_>>(), 0..=8),
        ops in proptest::collection::vec(op(), 0..40),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(run_model(initial, ops));
    }

    /// Whatever happens unannounced, a snapshot that says Ready for long
    /// enough agrees with the kernel.
    #[test]
    fn unannounced_changes_are_found_and_repaired(
        ops in proptest::collection::vec(
            (0..universe().len(), any::<bool>(), proptest::option::weighted(0.3, fault())),
            0..12,
        ),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(run_silent_model(ops));
    }
}
