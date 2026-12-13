// crates/ironbgpd/src/lock_timing.rs — write-lock wait/hold instrumentation for
// the shared `DaemonState` lock.
//
// PRODUCTION_READINESS.md PR-1 asks for a published capacity envelope and for
// proof that a slow operation on one peer does not stall every other peer.
// Both need a measurement of how long the single `Arc<RwLock<DaemonState>>`
// write lock is held, broken down by *what* held it. This module wraps
// `tokio::sync::RwLock::write()` so every instrumented acquisition records:
//
//   ironbgpd_state_lock_wait_seconds{kind}  — time spent queued for the lock
//   ironbgpd_state_lock_hold_seconds{kind}  — time the guard was alive
//
// `kind` is a small, fixed set of `&'static str` call-site names (never
// peer-derived), so cardinality is bounded by the number of instrumented
// sites.
//
// Hold time is measured from acquisition to `Drop`, so an explicit
// `drop(guard)` before an `.await` (the pattern throughout the event loop)
// ends the measurement at exactly that point. Holding a guard across an
// `.await` is therefore *included* in the hold time, which is the correct
// thing to report: that is time other tasks spend blocked.

use std::{
    ops::{Deref, DerefMut},
    time::{Duration, Instant},
};

use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A `RwLockWriteGuard` that records how long it was held when dropped.
///
/// Derefs transparently to the protected value, so call sites only change
/// from `lock.write().await` to `write_timed(&lock, "kind").await`.
pub(crate) struct TimedWriteGuard<'a, T> {
    guard: RwLockWriteGuard<'a, T>,
    kind: &'static str,
    acquired: Instant,
    /// Set when a test traces the lock ([`trace::start`]).
    #[cfg(test)]
    traced: Option<trace::Start>,
}

impl<'a, T> TimedWriteGuard<'a, T> {
    /// Wraps an already-acquired guard, recording the time spent waiting for
    /// it immediately and starting the hold-time clock.
    pub(crate) fn new(
        guard: RwLockWriteGuard<'a, T>,
        kind: &'static str,
        waited: Duration,
    ) -> Self {
        metrics::histogram!("ironbgpd_state_lock_wait_seconds", "kind" => kind)
            .record(waited.as_secs_f64());
        Self {
            guard,
            kind,
            acquired: Instant::now(),
            #[cfg(test)]
            traced: None,
        }
    }
}

impl<T> Deref for TimedWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for TimedWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for TimedWriteGuard<'_, T> {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(start) = self.traced.take() {
            trace::end(start, self.kind, self.acquired);
        }
        metrics::histogram!("ironbgpd_state_lock_hold_seconds", "kind" => self.kind)
            .record(self.acquired.elapsed().as_secs_f64());
    }
}

/// Acquires `lock` for writing, recording wait and (on drop) hold time under
/// the given `kind` label.
pub(crate) async fn write_timed<'a, T>(
    lock: &'a RwLock<T>,
    kind: &'static str,
) -> TimedWriteGuard<'a, T> {
    let start = Instant::now();
    #[cfg(not(test))]
    let guard = lock.write().await;
    #[cfg(test)]
    let (guard, enqueued) = trace::write_observed(lock).await;
    #[allow(unused_mut, reason = "set only in test builds")]
    let mut timed = TimedWriteGuard::new(guard, kind, start.elapsed());
    #[cfg(test)]
    {
        timed.traced = trace::begin(lock, enqueued);
    }
    timed
}

/// A `RwLockReadGuard` that records how long it was held when dropped. A
/// read hold does not block other readers, but it does block every writer
/// (the event loop included), so it is measured the same way.
pub(crate) struct TimedReadGuard<'a, T> {
    guard: RwLockReadGuard<'a, T>,
    kind: &'static str,
    acquired: Instant,
    /// Set when a test traces the lock ([`trace::start`]).
    #[cfg(test)]
    traced: Option<trace::Start>,
}

impl<T> Deref for TimedReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> Drop for TimedReadGuard<'_, T> {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(start) = self.traced.take() {
            trace::end(start, self.kind, self.acquired);
        }
        metrics::histogram!("ironbgpd_state_lock_hold_seconds", "kind" => self.kind)
            .record(self.acquired.elapsed().as_secs_f64());
    }
}

/// Acquires `lock` for reading, recording wait and (on drop) hold time under
/// the given `kind` label.
pub(crate) async fn read_timed<'a, T>(
    lock: &'a RwLock<T>,
    kind: &'static str,
) -> TimedReadGuard<'a, T> {
    let start = Instant::now();
    let guard = lock.read().await;
    metrics::histogram!("ironbgpd_state_lock_wait_seconds", "kind" => kind)
        .record(start.elapsed().as_secs_f64());
    TimedReadGuard {
        guard,
        kind,
        acquired: Instant::now(),
        #[cfg(test)]
        traced: trace::begin(lock, None),
    }
}

/// Test-only: a record of every timed hold of a lock a test traces, with when
/// it began and ended, the CPU time the holding thread spent in it, and (on
/// Linux) how long the thread was blocked in it.
///
/// A hold's wall-clock time includes any time its runnable thread waited for
/// a CPU: on a loaded machine, tens of milliseconds that no code of the
/// daemon spent (#253). The CPU time does not, so a test can bound the work
/// done under the lock without a real-time tolerance; and the begin and end
/// times let it count the holds that another task waited through. What is
/// left of the wall-clock time once CPU time and time waiting for a CPU are
/// taken out is time the thread was blocked (sleeping, or waiting for I/O or
/// a kernel lock), which would be the daemon's doing.
#[cfg(test)]
pub(crate) mod trace {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex, PoisonError};
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    use tokio::sync::RwLock;

    /// One timed hold of a traced lock.
    #[derive(Debug, Clone)]
    pub(crate) struct Hold {
        pub(crate) kind: &'static str,
        /// A write that had to wait: its place in [`sequence`] once it was in
        /// the lock's queue (taken after its request was first polled and
        /// found the lock taken, which queues it). `None` if it got the lock
        /// at once, and for reads.
        pub(crate) enqueued: Option<u64>,
        /// Its place in [`sequence`] once it held the lock.
        pub(crate) granted: u64,
        /// Its place in [`sequence`] just before it let the lock go, still
        /// holding it.
        pub(crate) released: u64,
        pub(crate) acquired: Instant,
        /// Wall-clock time from acquisition to release.
        pub(crate) wall: Duration,
        /// The CPU time the holding thread spent from acquisition to release;
        /// `None` if the guard was released on another thread (a hold across
        /// an `.await` on a multi-threaded runtime).
        pub(crate) cpu: Option<Duration>,
        /// Linux: the time the holding thread was blocked in the hold: its
        /// wall-clock time less its CPU time and its time waiting for a CPU
        /// (`/proc/thread-self/schedstat`). `None` elsewhere, or if released
        /// on another thread.
        pub(crate) blocked: Option<Duration>,
        /// What the holding thread did in the hold, by its own counters; `None`
        /// if released on another thread.
        pub(crate) usage: Option<Usage>,
    }

    /// The holding thread's counters over a hold: user and system CPU time,
    /// minor page faults, voluntary and involuntary context switches
    /// (`getrusage(RUSAGE_THREAD)`, Linux only: zero elsewhere, which has no
    /// per-thread `getrusage`), and the segments of growing tables it grew or
    /// split and the time that took (`ironbgp_rib::growing::stats`).
    #[derive(Debug, Clone, Copy, Default)]
    pub(crate) struct Usage {
        pub(crate) user: Duration,
        pub(crate) system: Duration,
        pub(crate) minor_faults: i64,
        pub(crate) voluntary: i64,
        pub(crate) involuntary: i64,
        pub(crate) grows: u64,
        pub(crate) grow_time: Duration,
        pub(crate) splits: u64,
        pub(crate) split_time: Duration,
    }

    #[cfg(target_os = "linux")]
    fn timeval(t: nix::sys::time::TimeVal) -> Duration {
        use nix::sys::time::TimeValLike;
        Duration::from_micros(u64::try_from(t.num_microseconds()).unwrap_or(0))
    }

    impl Usage {
        fn now() -> Self {
            let (grows, grow_time, splits, split_time) = ironbgp_rib::growing::stats::totals();
            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut usage = Self {
                grows,
                grow_time,
                splits,
                split_time,
                ..Self::default()
            };
            // `RUSAGE_THREAD` is Linux-only (#519); elsewhere the per-thread
            // counters stay zero, as `blocked` is `None` without schedstat.
            #[cfg(target_os = "linux")]
            if let Ok(r) =
                nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_THREAD)
            {
                usage.user = timeval(r.user_time());
                usage.system = timeval(r.system_time());
                usage.minor_faults = r.minor_page_faults();
                usage.voluntary = r.voluntary_context_switches();
                usage.involuntary = r.involuntary_context_switches();
            }
            usage
        }

        fn since(self, before: Self) -> Self {
            Self {
                user: self.user.saturating_sub(before.user),
                system: self.system.saturating_sub(before.system),
                minor_faults: self.minor_faults - before.minor_faults,
                voluntary: self.voluntary - before.voluntary,
                involuntary: self.involuntary - before.involuntary,
                grows: self.grows - before.grows,
                grow_time: self.grow_time.saturating_sub(before.grow_time),
                splits: self.splits - before.splits,
                split_time: self.split_time.saturating_sub(before.split_time),
            }
        }
    }

    /// One order for the events of every traced lock: a write enqueued, a hold
    /// granted, a hold about to be released. Grants and releases are taken
    /// under the lock, so for writes they follow the lock's own order. An
    /// enqueue is taken once the request is in the queue, so whatever is
    /// granted after it was granted after the request queued: descheduling
    /// the thread in between can only make it later, never invent an
    /// overtaking.
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The next number in the one order of traced lock events.
    pub(crate) fn sequence() -> u64 {
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }

    /// `lock.write()`, and, if the lock was taken when asked, the
    /// [`sequence`] number once the request was in its queue: the request is
    /// polled once (which queues it) and the number is taken only then.
    pub(super) async fn write_observed<T>(
        lock: &RwLock<T>,
    ) -> (tokio::sync::RwLockWriteGuard<'_, T>, Option<u64>) {
        use std::future::Future as _;
        use std::task::Poll;
        let mut write = std::pin::pin!(lock.write());
        let first = std::future::poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx))).await;
        match first {
            Poll::Ready(guard) => (guard, None),
            Poll::Pending => {
                let enqueued = sequence();
                (write.await, Some(enqueued))
            }
        }
    }

    /// The holds of each traced lock, by its address.
    static TRACED: LazyLock<Mutex<HashMap<usize, Vec<Hold>>>> = LazyLock::new(Default::default);

    fn traced() -> std::sync::MutexGuard<'static, HashMap<usize, Vec<Hold>>> {
        TRACED.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn address<T>(lock: &RwLock<T>) -> usize {
        std::ptr::from_ref(lock) as usize
    }

    /// Records every timed hold of `lock` until the result is dropped.
    pub(crate) fn start<T>(lock: &RwLock<T>) -> Tracing {
        let addr = address(lock);
        traced().insert(addr, Vec::new());
        Tracing { addr }
    }

    /// A lock being traced; see [`start`].
    pub(crate) struct Tracing {
        addr: usize,
    }

    impl Tracing {
        /// The holds released so far, in the order they were released.
        pub(crate) fn holds(&self) -> Vec<Hold> {
            traced().get(&self.addr).cloned().unwrap_or_default()
        }
    }

    impl Drop for Tracing {
        fn drop(&mut self) {
            traced().remove(&self.addr);
        }
    }

    /// Where a hold of a traced lock began.
    #[derive(Clone, Copy)]
    pub(crate) struct Start {
        addr: usize,
        thread: ThreadId,
        cpu: Duration,
        queued: Option<Duration>,
        enqueued: Option<u64>,
        granted: u64,
        usage: Usage,
    }

    /// For a hold of `lock` just acquired: `Some` if it is traced.
    pub(super) fn begin<T>(lock: &RwLock<T>, enqueued: Option<u64>) -> Option<Start> {
        let addr = address(lock);
        if !traced().contains_key(&addr) {
            return None;
        }
        Some(Start {
            addr,
            thread: std::thread::current().id(),
            enqueued,
            granted: sequence(),
            queued: waiting_for_a_cpu(),
            cpu: thread_cpu(),
            usage: Usage::now(),
        })
    }

    /// Records the hold that `start` began, of `kind`, acquired at `acquired`.
    pub(super) fn end(start: Start, kind: &'static str, acquired: Instant) {
        let released_at = sequence();
        let (cpu, queued, released) = (thread_cpu(), waiting_for_a_cpu(), Instant::now());
        let wall = released - acquired;
        let same = std::thread::current().id() == start.thread;
        let cpu = same.then(|| cpu.saturating_sub(start.cpu));
        let usage = same.then(|| Usage::now().since(start.usage));
        let blocked = match (cpu, start.queued, queued) {
            (Some(cpu), Some(before), Some(after)) => Some(
                wall.saturating_sub(cpu)
                    .saturating_sub(after.saturating_sub(before)),
            ),
            _ => None,
        };
        let hold = Hold {
            kind,
            enqueued: start.enqueued,
            granted: start.granted,
            released: released_at,
            acquired,
            wall,
            cpu,
            blocked,
            usage,
        };
        if let Some(holds) = traced().get_mut(&start.addr) {
            holds.push(hold);
        }
    }

    /// The CPU time this thread has used.
    pub(crate) fn thread_cpu() -> Duration {
        use nix::time::{ClockId, clock_gettime};
        let t = clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID)
            .expect("clock_gettime(CLOCK_THREAD_CPUTIME_ID)");
        Duration::from(t)
    }

    /// How long this thread has waited, runnable, for a CPU (the second
    /// field of `/proc/thread-self/schedstat`, in nanoseconds), on Linux.
    fn waiting_for_a_cpu() -> Option<Duration> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
        let nanos = stat.split_whitespace().nth(1)?.parse().ok()?;
        Some(Duration::from_nanos(nanos))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;

    /// Same isolated-recorder pattern as `metrics::tests::capture`.
    fn capture(f: impl FnOnce()) -> HashMap<(String, Vec<(String, String)>), DebugValue> {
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

    fn kind_label(kind: &str) -> Vec<(String, String)> {
        vec![("kind".to_string(), kind.to_string())]
    }

    fn histogram_samples(value: &DebugValue) -> Vec<f64> {
        match value {
            DebugValue::Histogram(v) => v.iter().map(|f| f.into_inner()).collect(),
            other => panic!("expected histogram, got {other:?}"),
        }
    }

    /// The wait duration handed to `new` is recorded verbatim, and the hold
    /// duration is recorded once, at drop, covering at least the time the
    /// guard was actually alive.
    #[test]
    fn records_wait_on_construction_and_hold_on_drop() {
        let lock = RwLock::new(0_u32);
        let snap = capture(|| {
            let guard = lock.try_write().expect("uncontended");
            let guard = TimedWriteGuard::new(guard, "unit", Duration::from_millis(7));
            std::thread::sleep(Duration::from_millis(20));
            drop(guard);
        });

        let waits = histogram_samples(
            &snap[&(
                "ironbgpd_state_lock_wait_seconds".to_string(),
                kind_label("unit"),
            )],
        );
        assert_eq!(waits.len(), 1);
        assert!((waits[0] - 0.007).abs() < 1e-9, "wait was {}", waits[0]);

        let holds = histogram_samples(
            &snap[&(
                "ironbgpd_state_lock_hold_seconds".to_string(),
                kind_label("unit"),
            )],
        );
        assert_eq!(holds.len(), 1);
        assert!(holds[0] >= 0.020, "hold was {}", holds[0]);
    }

    /// Hold time must not be recorded until the guard drops — a still-alive
    /// guard has produced no hold sample yet.
    #[test]
    fn hold_not_recorded_while_guard_alive() {
        let lock = RwLock::new(0_u32);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let mut guard_slot = None;
        metrics::with_local_recorder(&recorder, || {
            let guard = lock.try_write().expect("uncontended");
            guard_slot = Some(TimedWriteGuard::new(guard, "alive", Duration::ZERO));
        });
        let has_hold = snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .any(|(k, ..)| k.key().name() == "ironbgpd_state_lock_hold_seconds");
        assert!(!has_hold, "hold sample emitted before drop");
        drop(guard_slot);
    }

    /// The wrapper is a transparent `Deref`/`DerefMut` to the protected value.
    #[test]
    fn derefs_to_inner_value() {
        let lock = RwLock::new(vec![1, 2, 3]);
        let mut guard = TimedWriteGuard::new(
            lock.try_write().expect("uncontended"),
            "deref",
            Duration::ZERO,
        );
        guard.push(4);
        assert_eq!(guard.len(), 4);
        assert_eq!(*guard, vec![1, 2, 3, 4]);
    }

    /// A read guard records one wait and, at drop, one hold.
    #[test]
    fn read_guard_records_wait_and_hold() {
        let lock = RwLock::new(1_u32);
        let snap = capture(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let guard = runtime.block_on(read_timed(&lock, "reader"));
            assert_eq!(*guard, 1);
            std::thread::sleep(Duration::from_millis(5));
            drop(guard);
        });
        let key = |name: &str| (name.to_string(), kind_label("reader"));
        assert_eq!(
            histogram_samples(&snap[&key("ironbgpd_state_lock_wait_seconds")]).len(),
            1
        );
        let holds = histogram_samples(&snap[&key("ironbgpd_state_lock_hold_seconds")]);
        assert!(holds.len() == 1 && holds[0] >= 0.005, "{holds:?}");
    }

    /// `write_timed` still provides mutual exclusion: a second writer queues
    /// behind a held guard for at least as long as the holder keeps it. (The
    /// metric values themselves are asserted by the synchronous tests above;
    /// this one guards against the wrapper changing locking behaviour.)
    #[tokio::test(flavor = "current_thread")]
    async fn write_timed_wait_reflects_contention() {
        let lock = std::sync::Arc::new(RwLock::new(()));
        let first = write_timed(&lock, "holder").await;

        let waiter_lock = std::sync::Arc::clone(&lock);
        let queued = tokio::spawn(async move {
            let start = Instant::now();
            let g = write_timed(&waiter_lock, "waiter").await;
            let waited = start.elapsed();
            drop(g);
            waited
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(first);
        let queue_time = queued.await.expect("queued task");
        assert!(
            queue_time >= Duration::from_millis(25),
            "waiter should have queued behind the holder, waited {queue_time:?}"
        );
    }

    /// A traced lock records each hold with its thread's CPU time, which
    /// leaves out time the thread was off the CPU (here asleep, standing in
    /// for being descheduled) and counts time it worked; an untraced lock
    /// records nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn a_trace_separates_work_from_time_off_the_cpu() {
        let lock = RwLock::new(());
        let untraced = RwLock::new(());
        let tracing = trace::start(&lock);

        let guard = write_timed(&lock, "asleep").await;
        std::thread::sleep(Duration::from_millis(30));
        drop(guard);
        let guard = read_timed(&lock, "working").await;
        let start = trace::thread_cpu();
        while trace::thread_cpu().saturating_sub(start) < Duration::from_millis(30) {}
        drop(guard);
        drop(write_timed(&untraced, "untraced").await);

        let holds = tracing.holds();
        assert_eq!(
            holds.iter().map(|h| h.kind).collect::<Vec<_>>(),
            ["asleep", "working"]
        );
        let (asleep, working) = (&holds[0], &holds[1]);
        assert!(asleep.wall >= Duration::from_millis(30), "{asleep:?}");
        assert!(
            asleep.cpu.unwrap() < Duration::from_millis(15),
            "{asleep:?}"
        );
        assert!(
            working.cpu.unwrap() >= Duration::from_millis(30),
            "{working:?}"
        );
        if cfg!(target_os = "linux") {
            assert!(
                asleep.blocked.unwrap() >= Duration::from_millis(25),
                "{asleep:?}"
            );
            assert!(
                working.blocked.unwrap() < Duration::from_millis(15),
                "{working:?}"
            );
        }
    }
}
