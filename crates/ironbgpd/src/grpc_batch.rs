//! A management batch applied in bounded holds of the state lock (#281,
//! ADR-064).
//!
//! `OriginateRoutes` and `WithdrawOriginatedRoutes` take up to 4 MiB of
//! entries (`MAX_REQUEST_BYTES`), some 144,000 routes. Applied in one hold of
//! the write lock, a single change (a block) waited for all of them: its
//! latency grew with whatever batch happened to be in front of it. Here a
//! batch is applied as consecutive runs of its entries, in request order, each
//! in its own hold, and each hold stops after the outbound walk's limits
//! ([`HoldLimits::DAEMON`]: 4,096 entries or 2 ms, whichever comes first;
//! ADR-022). tokio's `RwLock` is first in, first out, so a writer that queued
//! while the batch held the lock gets it before the batch's next hold: a single
//! change waits through at most one hold of a batch, whatever its size.
//!
//! # What a caller and a reader can see
//!
//! - **Validation comes first.** Everything that can refuse a request is
//!   checked before its first entry is applied, so a refused request still
//!   changes nothing.
//! - **A batch is not atomic to readers.** A listing, a `WatchRoutes`
//!   subscriber and every peer can see the first runs of a batch before the
//!   rest. Each entry is applied whole, in one hold, together with what it
//!   changes for peers, exactly as a single `OriginateRoute` of it would be.
//! - **Per-prefix order is the lock's order.** A single change to a prefix the
//!   batch also names lands before or after the batch's entry for it, and the
//!   later of the two is what stays. Which one is later is decided by which
//!   took the lock first; a change made after the batch was answered is
//!   always later.
//! - **Stopping part way.** A batch applied in full is answered with its
//!   count. If the daemon starts to shut down, no further hold is taken and
//!   the call fails with `UNAVAILABLE`, naming how many entries, from the
//!   first in request order, were applied. If the caller goes away (a
//!   cancelled call, a deadline, a lost connection) the handler is dropped
//!   between two holds: the entries applied so far stay, the rest are not
//!   applied, and the caller has no answer. Both are an unknown outcome, which
//!   a controller resolves the way it resolves any other: by reading
//!   `ListOriginatedRoutes` or sending its desired state again.

use std::fmt::Write as _;

use tokio::sync::RwLock;

use std::sync::Arc;

use crate::DaemonState;
use crate::daemon::{HoldBudget, HoldLimits, TIME_CHECK};
use crate::management::Lifecycle;
use crate::originated_store::{Changes, Key, OriginatedStore};

/// How a batch is applied: the limits of each hold, and whether the daemon is
/// stopping.
#[derive(Clone)]
pub(crate) struct Holds {
    pub(crate) limits: HoldLimits,
    pub(crate) lifecycle: Lifecycle,
    /// Test only: told after every hold that leaves work, with how many
    /// entries have been applied; the batch waits for the reply before it asks
    /// for the lock again. Lets a test put other changes between two holds.
    #[cfg(test)]
    pub(crate) between: Option<tokio::sync::mpsc::Sender<Between>>,
    /// Test only: told, with the end of the run, once a hold's originations
    /// are written and flushed and before the batch asks for the state lock
    /// ([`apply_journalled`] with [`Write::Before`]). The batch waits for room
    /// in the channel. Lets a test observe that a run is on disk and not yet
    /// applied.
    #[cfg(test)]
    pub(crate) written: Option<tokio::sync::mpsc::Sender<usize>>,
}

impl Holds {
    /// The daemon's own: [`HoldLimits::DAEMON`].
    pub(crate) fn daemon(lifecycle: Lifecycle) -> Self {
        Self {
            limits: HoldLimits::DAEMON,
            lifecycle,
            #[cfg(test)]
            between: None,
            #[cfg(test)]
            written: None,
        }
    }
}

impl Default for Holds {
    /// [`HoldLimits::default`] (count only in unit tests, which are slow
    /// unoptimised), and a daemon that is not stopping.
    fn default() -> Self {
        Self {
            limits: HoldLimits::default(),
            lifecycle: Lifecycle::default(),
            #[cfg(test)]
            between: None,
            #[cfg(test)]
            written: None,
        }
    }
}

/// Test only: a batch paused between two holds; see `Holds::between`.
#[cfg(test)]
pub(crate) struct Between {
    /// Entries applied so far, from the first in request order.
    pub(crate) applied: usize,
    /// Send (or drop) to let the batch go on.
    pub(crate) resume: tokio::sync::oneshot::Sender<()>,
}

/// The daemon began to shut down part way through a batch; see
/// [`apply_in_holds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stopped {
    /// Entries applied, from the first in request order.
    pub(crate) applied: usize,
}

impl Stopped {
    /// The status a stopped batch of `total` entries is answered with.
    pub(crate) fn status(self, total: usize) -> tonic::Status {
        let applied = self.applied;
        tonic::Status::unavailable(if applied == 0 {
            format!("ironbgpd is shutting down; none of the {total} entries was applied")
        } else {
            format!(
                "ironbgpd is shutting down; the first {applied} of the {total} entries, in \
                 request order, were applied and the rest were not"
            )
        })
    }
}

/// The most bytes of a status message an origination RPC answers with.
///
/// A status message travels in the `grpc-message` trailer, which is one
/// header of the response's last HTTP/2 header block. A receiver refuses a
/// header block over its `SETTINGS_MAX_HEADER_LIST_SIZE`, and then the caller
/// sees a transport error in place of the status: the reason a request was
/// refused is lost, and so is the fact that nothing was applied. hyper's
/// default, which tonic clients use, is 16 KiB; gRPC's C core (Python, C++,
/// Ruby clients) takes 8 KiB by default. The message is percent-encoded on the
/// wire, at most three bytes for each byte of it, so 1 KiB of message is at
/// most 3 KiB of trailer, which leaves room for the other trailers under the
/// smaller of the two. A request that is refused for many entries is
/// described by a count and the first few ([`bounded_list`]); any other
/// message is cut at this length ([`bounded`]).
pub(crate) const MESSAGE_BYTES: usize = 1024;

/// A message for a request refused because of `problems` (one line each, in
/// request order), at most [`MESSAGE_BYTES`] long: how many problems there
/// are, then as many of the first as fit, then how many are not shown. `what`
/// says what follows from them ("nothing was originated").
pub(crate) fn bounded_list(problems: &[String], what: &str) -> String {
    const MORE: usize = 48; // "; and 4294967295 more not shown", with room.
    let mut message = format!("{} problem(s), {what}: ", problems.len());
    for (shown, problem) in problems.iter().enumerate() {
        let separator = if shown == 0 { "" } else { "; " };
        let room = MESSAGE_BYTES.saturating_sub(message.len() + separator.len() + MORE);
        if problem.len() <= room {
            message.push_str(separator);
            message.push_str(problem);
            continue;
        }
        // Even the first does not fit whole: show its start, and count it as
        // shown.
        let partly = usize::from(shown == 0);
        if partly == 1 {
            message.push_str(truncated(problem, room));
            message.push('…');
        }
        let rest = problems.len() - shown - partly;
        if rest > 0 {
            let _ = write!(message, "; and {rest} more not shown");
        }
        break;
    }
    truncated(&message, MESSAGE_BYTES).to_owned()
}

/// `status`, details included, with its message cut to [`MESSAGE_BYTES`] (a message that echoes a
/// request's field can be as long as the request).
pub(crate) fn bounded(status: tonic::Status) -> tonic::Status {
    if status.message().len() <= MESSAGE_BYTES {
        return status;
    }
    let cut = format!(
        "{}… ({} bytes, cut)",
        truncated(status.message(), MESSAGE_BYTES - 32),
        status.message().len()
    );
    let details = tonic::codegen::Bytes::copy_from_slice(status.details());
    tonic::Status::with_details(status.code(), cut, details)
}

/// The longest prefix of `s` of at most `bytes` bytes that ends on a character
/// boundary.
fn truncated(s: &str, bytes: usize) -> &str {
    let mut end = bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Runs `judge`, the parsing and checking of a whole batch before any of it
/// is applied, on the blocking pool rather than on an async worker.
///
/// It takes no lock, but it is CPU proportional to the batch: some 600 ms for
/// a batch of the largest size in a debug build on a loaded 2-CPU host. On an
/// async worker it would run nothing else for that long, so a single change
/// whose connection was queued on that worker waited for it before it even
/// asked for the lock (the 580 ms seen in CI; ADR-064). If the caller goes
/// away meanwhile, `judge` still runs to the end; it changes nothing.
pub(crate) async fn off_the_runtime<T: Send + 'static>(
    judge: impl FnOnce() -> Result<T, tonic::Status> + Send + 'static,
) -> Result<T, tonic::Status> {
    tokio::task::spawn_blocking(judge)
        .await
        .map_err(|e| tonic::Status::internal(format!("judging the batch failed: {e}")))?
}

/// Runs `log` on the blocking pool, as [`off_the_runtime`] does, in the
/// caller's log dispatcher and span: a thread of the pool has neither of its
/// own, and a test that captures the log sets them on its own thread only.
/// Its lines wait for the log's reader while that reads (ADR-094).
/// A failure to run it loses only log lines, so it is not an error.
pub(crate) async fn off_the_runtime_logging(log: impl FnOnce() + Send + 'static) {
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let span = tracing::Span::current();
    let _ = tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            span.in_scope(|| crate::log_queue::with_back_pressure(log));
        });
    })
    .await;
}

/// `Mutant::BatchPanicsAfterARun`: panics with a run applied and the hold's
/// write guard held, as a defect in `apply` would.
#[cfg(test)]
fn panic_after_a_run() {
    use crate::daemon::mutants::{Mutant, active};
    assert!(
        !active(Mutant::BatchPanicsAfterARun),
        "injected panic in a batch hold after one run (#528)"
    );
}

/// Entries put through `apply` at a time within a hold, between readings of
/// the clock. A hold can run over its time by at most one such run.
const STEP: usize = TIME_CHECK;

/// Applies `total` entries in holds of `state`'s write lock, recorded as
/// `kind` (`ironbgpd_state_lock_hold_seconds{kind}`, one sample per hold).
/// `apply(state, n)` applies the next `n` entries, in request order; it is
/// called with runs of at most [`STEP`], at least one per hold, so a batch
/// always progresses.
///
/// Before each hold does anything it checks whether the daemon is stopping;
/// if so it returns how many entries were applied. Dropping the returned
/// future between two holds leaves the entries applied so far.
pub(crate) async fn apply_in_holds(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    mut apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    let mut applied = 0;
    while applied < total {
        let mut guard = crate::lock_timing::write_timed(state, kind).await;
        // Under the lock: a shutdown that began before this hold took it
        // (`refuse_mutations` comes first in the shutdown sequence) stops the
        // batch here, and one that begins during the hold waits for it, as it
        // would for any single change already applying.
        if holds.lifecycle.refuses_changes() {
            return Err(Stopped { applied });
        }
        let mut budget = HoldBudget::new(holds.limits);
        loop {
            let n = budget.left().min(STEP).min(total - applied).max(1);
            apply(&mut guard, n);
            applied += n;
            #[cfg(test)]
            panic_after_a_run();
            budget.spend(n);
            budget.check();
            if applied == total || budget.spent() {
                break;
            }
        }
        drop(guard);
        if applied == total {
            break;
        }
        #[cfg(test)]
        if let Some(between) = &holds.between {
            let (resume, resumed) = tokio::sync::oneshot::channel();
            if between.send(Between { applied, resume }).await.is_ok() {
                let _ = resumed.await;
            }
        }
        // Writers queued meanwhile are ahead in the lock's queue already;
        // this lets tasks that are ready but have not queued yet ask too.
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// When a batch writes an entry to the originated-route store, relative to
/// applying it (ADR-073): an origination before, so the store is never short
/// of the RIB; a withdrawal after, for the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Write {
    Before,
    After,
}

/// Entries a batch writes to the originated-route store in one turn at the
/// journal, before applying any of them (ADR-088). A single change waits for
/// at most one such write: at some 60 bytes a route, about 1 MiB into the
/// page cache, well under a hold. Correctness does not depend on it; it only
/// bounds how many writes, and so flushes, a batch makes.
pub(crate) const WRITE_CHUNK: usize = 16_384;

/// A batch's entries as the originated-route store sees them.
pub(crate) struct Stored<'a> {
    pub(crate) store: &'a OriginatedStore,
    /// Each entry's prefix, in request order.
    pub(crate) keys: Arc<[Key]>,
    /// For originations, [`crate::originated_store::index`] of `keys`; for
    /// withdrawals, unused.
    pub(crate) index: Arc<[(Key, u32)]>,
}

/// [`apply_in_holds`], with each entry also written to the originated-route
/// `store` (`None`: written nowhere, and exactly [`apply_in_holds`]).
/// `records(range)` encodes the store's records for the entries in `range`,
/// in request order. Nothing is answered before a flush covers every record
/// written for what was applied (ADR-073, ADR-088).
///
/// **Originations** ([`Write::Before`]) are written first, all of them, a
/// [`WRITE_CHUNK`] per turn at the journal, and are then *pending*
/// ([`crate::originated_store::Pending`]). They are applied in holds as flushes
/// cover them: a hold applies only entries whose records a finished flush
/// covers, and stops at the hold's limits as [`apply_in_holds`] does. One
/// flush covers every chunk written before it began, so a batch makes a few
/// flushes, not one a hold (#548). The journal is not held while applying,
/// so a single change waits for at most one chunk's write at the journal and
/// one hold at the state lock (ADR-064).
///
/// A change to a prefix applied between a pending entry's write and its
/// apply (a single change, or another batch) makes it dirty
/// ([`crate::originated_store::Pending`]): the hold stops before it, and it is
/// written again, and flushed, before it is applied. So the RIB's order is
/// still the state lock's, as without the store, and the file's last record
/// of each prefix is the change applied last.
///
/// **Withdrawals** ([`Write::After`]) take the journal for one hold at a
/// time: applied, then written, then the journal is released. They are not
/// flushed hold by hold; the batch waits once, at the end, for a flush that
/// covers its last write. A withdrawal not yet on disk leaves the store with
/// a route the RIB no longer has, which is allowed.
///
/// However a batch stops (a shutdown, a caller that goes away, a failed
/// write), the store holds every route the RIB does, and perhaps more.
#[allow(clippy::too_many_arguments, reason = "one per part of a hold")]
pub(crate) async fn apply_journalled(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    store: Option<Stored<'_>>,
    write: Write,
    records: impl FnMut(std::ops::Range<usize>) -> Changes,
    apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    let Some(stored) = store else {
        return apply_in_holds(state, kind, holds, total, apply).await;
    };
    #[cfg(test)]
    if crate::daemon::mutants::active(crate::daemon::mutants::Mutant::BatchHoldsJournal) {
        return holds_journal(
            state,
            kind,
            holds,
            total,
            stored.store,
            write,
            records,
            apply,
        )
        .await;
    }
    #[cfg(test)]
    if write == Write::Before
        && crate::daemon::mutants::active(crate::daemon::mutants::Mutant::StoreFlushPerHold)
    {
        return flush_per_hold(state, kind, holds, total, stored.store, records, apply).await;
    }
    match write {
        Write::Before => originations(state, kind, holds, total, &stored, records, apply).await,
        Write::After => withdrawals(state, kind, holds, total, &stored, records, apply).await,
    }
}

/// `Mutant::BatchHoldsJournal`: the journal held across the whole batch, as
/// before #523.
#[cfg(test)]
#[allow(clippy::too_many_arguments, reason = "as apply_journalled")]
async fn holds_journal(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    store: &OriginatedStore,
    write: Write,
    mut records: impl FnMut(std::ops::Range<usize>) -> Changes,
    apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    let mut journal = store.journal().await;
    if write == Write::Before {
        journal.persist(records(0..total)).await;
    }
    apply_in_holds(state, kind, holds, total, apply).await?;
    if write == Write::After {
        journal.persist(records(0..total)).await;
    }
    Ok(())
}

/// `Mutant::StoreFlushPerHold`: each hold's originations written at the
/// journal just before the hold, and applied only once a flush covers them,
/// as #536 did. The next write waits for that flush, so no flush can cover
/// more than one hold's entries: one flush a hold, the cost ADR-088 removed.
#[cfg(test)]
async fn flush_per_hold(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    store: &OriginatedStore,
    mut records: impl FnMut(std::ops::Range<usize>) -> Changes,
    mut apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    let mut applied = 0;
    while applied < total {
        let end = (applied + holds.limits.prefixes).min(total);
        let mut journal = store.journal().await;
        let at = journal.write(records(applied..end)).await;
        drop(journal);
        if let Some(at) = at {
            store.durable(at.end).await;
        }
        let mut guard = crate::lock_timing::write_timed(state, kind).await;
        apply(&mut guard, end - applied);
        drop(guard);
        applied = end;
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// [`apply_journalled`] for originations.
async fn originations(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    stored: &Stored<'_>,
    mut records: impl FnMut(std::ops::Range<usize>) -> Changes,
    mut apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    let store = stored.store;
    let pending = store.pending_entries(Arc::clone(&stored.keys), Arc::clone(&stored.index));
    // Write everything first, a chunk per turn at the journal.
    let mut written = 0;
    while written < total {
        let mut journal = store.journal().await;
        // Nothing more is written once the daemon is stopping.
        if holds.lifecycle.refuses_changes() {
            return Err(Stopped { applied: 0 });
        }
        let end = (written + WRITE_CHUNK).min(total);
        let Some(at) = journal.write(records(written..end)).await else {
            // The store is off (it failed): apply without it, as before.
            drop(journal);
            return apply_in_holds(state, kind, holds, total, apply).await;
        };
        pending.written(written, end, at);
        drop(journal);
        written = end;
        #[cfg(test)]
        if let Some(hook) = &holds.written {
            let _ = hook.send(end).await;
        }
    }
    let limits = holds.limits;
    let mut applied = 0;
    while applied < total {
        // The next entry's record on disk first.
        if let Some(end) = pending.end_of(applied)
            && !store_applies_before_flush()
        {
            store.durable(end).await;
        }
        let durable = store.durable_now();
        let until = if durable.off || store_applies_before_flush() {
            total
        } else {
            pending
                .durable_until(applied, total, durable.upto)
                .max(applied + 1)
        };
        let mut guard = crate::lock_timing::write_timed(state, kind).await;
        if holds.lifecycle.refuses_changes() {
            return Err(Stopped { applied });
        }
        let mut budget = HoldBudget::new(limits);
        loop {
            let mut n = budget.left().min(STEP).min(until - applied).max(1);
            if let Some(dirty) = pending.first_dirty(applied..applied + n) {
                n = dirty - applied;
            }
            if n == 0 {
                break;
            }
            apply(&mut guard, n);
            pending.applied(applied..applied + n);
            applied += n;
            #[cfg(test)]
            panic_after_a_run();
            budget.spend(n);
            budget.check();
            if applied == until || budget.spent() {
                break;
            }
        }
        // Dirty: overtaken since it was written. Checked under the lock
        // that would apply it; written again before it is.
        let dirty = applied < total && pending.first_dirty(applied..applied + 1).is_some();
        drop(guard);
        if dirty {
            let mut journal = store.journal().await;
            if holds.lifecycle.refuses_changes() {
                return Err(Stopped { applied });
            }
            let Some(at) = journal.write(records(applied..applied + 1)).await else {
                // The store is off (it failed): apply the rest without it.
                drop(journal);
                return apply_rest(state, kind, holds, total, applied, apply).await;
            };
            pending.rewritten(applied, at);
        }
        if applied == total {
            break;
        }
        between(holds, applied).await;
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// The store went off part way: the rest of a batch is applied without it.
async fn apply_rest(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    applied: usize,
    mut apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    apply_in_holds(state, kind, holds, total - applied, |s, n| apply(s, n))
        .await
        .map_err(|stopped| Stopped {
            applied: applied + stopped.applied,
        })
}

/// [`apply_journalled`] for withdrawals.
async fn withdrawals(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    holds: &Holds,
    total: usize,
    stored: &Stored<'_>,
    mut records: impl FnMut(std::ops::Range<usize>) -> Changes,
    mut apply: impl FnMut(&mut DaemonState, usize),
) -> Result<(), Stopped> {
    let store = stored.store;
    let turns = store.batch_turns();
    let mut last = None;
    let mut applied = 0;
    let stopped = loop {
        if applied == total {
            break None;
        }
        let mut journal = store.journal().await;
        if holds.lifecycle.refuses_changes() {
            break Some(Stopped { applied });
        }
        let mut guard = crate::lock_timing::write_timed(state, kind).await;
        if holds.lifecycle.refuses_changes() {
            break Some(Stopped { applied });
        }
        let start = applied;
        let mut budget = HoldBudget::new(holds.limits);
        loop {
            let n = budget.left().min(STEP).min(total - applied).max(1);
            apply(&mut guard, n);
            // Originations of these prefixes written before are overtaken.
            store.pending.withdrawn(&stored.keys[applied..applied + n]);
            applied += n;
            #[cfg(test)]
            panic_after_a_run();
            budget.spend(n);
            budget.check();
            if applied == total || budget.spent() {
                break;
            }
        }
        drop(guard);
        turns.hold_applied();
        last = journal.write(records(start..applied)).await.or(last);
        drop(journal);
        if applied == total {
            break None;
        }
        between(holds, applied).await;
        // A single change queued for the journal meanwhile is ahead of the
        // batch's next turn already; this lets tasks that are ready but have
        // not queued yet ask too.
        tokio::task::yield_now().await;
    };
    // Answered, even as stopped, only once what was applied is on disk.
    if let Some(at) = last
        && !store_answers_before_flush()
    {
        store.durable(at.end).await;
    }
    stopped.map_or(Ok(()), Err)
}

/// Test only: the pause after a hold that leaves work (`Holds::between`).
#[cfg_attr(not(test), allow(clippy::unused_async))]
async fn between(holds: &Holds, applied: usize) {
    #[cfg(test)]
    if let Some(between) = &holds.between {
        let (resume, resumed) = tokio::sync::oneshot::channel();
        if between.send(Between { applied, resume }).await.is_ok() {
            let _ = resumed.await;
        }
    }
    #[cfg(not(test))]
    let _ = (holds, applied);
}

/// `Mutant::StoreAppliesBeforeFlush`: an origination applied without waiting
/// for the flush that covers its record.
pub(crate) fn store_applies_before_flush() -> bool {
    #[cfg(test)]
    return crate::daemon::mutants::active(crate::daemon::mutants::Mutant::StoreAppliesBeforeFlush);
    #[cfg(not(test))]
    false
}

/// `Mutant::StoreAnswersBeforeFlush`: a withdrawal answered without waiting
/// for the flush that covers its record.
pub(crate) fn store_answers_before_flush() -> bool {
    #[cfg(test)]
    return crate::daemon::mutants::active(crate::daemon::mutants::Mutant::StoreAnswersBeforeFlush);
    #[cfg(not(test))]
    false
}

/// Reads `total` entries in holds of `state`'s read lock, recorded as `kind`,
/// with the same limits as [`apply_in_holds`]: `check(state, n)` checks the
/// next `n` entries. For validation that must see a whole request before any
/// of it is applied, without holding off writers for the whole request.
pub(crate) async fn read_in_holds(
    state: &RwLock<DaemonState>,
    kind: &'static str,
    limits: HoldLimits,
    total: usize,
    mut check: impl FnMut(&DaemonState, usize),
) {
    let mut checked = 0;
    while checked < total {
        let guard = crate::lock_timing::read_timed(state, kind).await;
        let mut budget = HoldBudget::new(limits);
        loop {
            let n = budget.left().min(STEP).min(total - checked).max(1);
            check(&guard, n);
            checked += n;
            budget.spend(n);
            budget.check();
            if checked == total || budget.spent() {
                break;
            }
        }
        drop(guard);
        tokio::task::yield_now().await;
    }
}
