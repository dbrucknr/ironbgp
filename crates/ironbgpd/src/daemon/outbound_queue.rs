//! What each Established session still owes its peer, per address family.
//!
//! # State contract (#281)
//!
//! - **Desired state.** A peer's Adj-RIB-Out (`adj_ribs_out*`) is what the
//!   peer is to hold, for every prefix a walk has visited (below): every
//!   producer (UPDATE processing, origination, import policy changes,
//!   Graceful Restart, a walk's visit) changes it at once, under the state
//!   lock.
//! - **Pending work.** Two [`DirtySet`]s list the prefixes whose state at the
//!   peer may differ from the Adj-RIB-Out, each in the order they were first
//!   marked, each with whether the peer held the prefix when it was marked
//!   ([`Entry::was_advertised`]): [`FamilyQueue::walked`], what a walk found
//!   owed, and [`FamilyQueue::changes`], what changed outside a walk. A
//!   prefix is in at most one of them, once, however often it changes before
//!   it is sent.
//! - **Built at send time.** The UPDATE for a prefix is built from the
//!   Adj-RIB-Out as it is when the UPDATE is handed to the session, never from
//!   a copy taken when the prefix was marked: what the peer is owed
//!   (`AdjRibOut::owed`), which is the route the Adj-RIB-Out holds unless the
//!   peer holds it already; else a withdrawal, if the peer holds a route; else
//!   nothing. So a change that comes while the prefix is waiting is not
//!   overwritten by an older version of it (RFC 4271 §3.1: a peer keeps the
//!   route it was sent last), and a change back to what the peer holds, or an
//!   announcement withdrawn before it went, sends nothing (§9.2: "SHOULD NOT
//!   advertise ... the same BGP route as was previously advertised"). The
//!   Adj-RIB-Out learns what the peer holds when the UPDATE is accepted
//!   (`AdjRibOut::sent`).
//! - **Removed only once accepted.** A prefix leaves its set only when the
//!   session's queue has accepted the UPDATE that carries it. A full queue
//!   (`TrySendError::Full`) means wait, with everything still pending. A
//!   closed one (`TrySendError::Closed`) means that session is over: its work
//!   is dropped, walks included, as the session's own routes are (RFC 4271
//!   §3.1), and the next session starts from a fresh initial walk.
//! - **One session.** A [`PeerQueue`] belongs to one Established session
//!   ([`PeerQueue::generation`]) and to that session's UPDATE queue
//!   (`ironbgp_session::transport::UpdateSender`): it is made when the
//!   session is Established and dropped when it ends. Nothing marked for one
//!   session, no walk, no End-of-RIB state and no wake-up, outlives it.
//! - **A withdrawal waits for what takes over from it** (ADR-101, `overlap.rs`).
//!   [`FamilyQueue::unsent`] lists every announcement owed, with the step of
//!   [`FamilyQueue::clock`] since which it has been: exactly what
//!   `AdjRibOut::owes` says, whenever the coalescing buffers are applied. A
//!   withdrawal that overlaps one as old as itself is set aside in its set
//!   ([`DirtySet::set_aside`]), still pending, and waits its turn in
//!   [`FamilyQueue::waiting`].
//! - **An urgent change keeps its class until it is sent** (#789, ADR-122). A
//!   pending prefix can be urgent ([`FamilyQueue::make_urgent`]), in whichever
//!   set it is. It leaves the order of its set for one of its own, by the time
//!   it became urgent, and stays urgent through any later change to it, an
//!   ordinary one too, until its UPDATE is accepted or nothing is owed. A
//!   change that MRAI holds is not pending yet: that it is urgent is kept
//!   beside the queue until the hold ends. The class says when a prefix goes,
//!   never what is sent for it.
//! - **Both families get their turns.** Each kind of work (walked prefixes,
//!   later changes, urgent changes, and the withdrawals that wait in each of
//!   the last two) keeps its own rotation between the families
//!   ([`PeerQueue::next_first`]): a turn starts with the family that was not
//!   served last in a turn of that kind. A later turn sends one UPDATE, so
//!   while both families have later changes pending they get every other
//!   later-change UPDATE, whichever family is walking: a family's later
//!   changes wait at most one later-change UPDATE of the other's, so at most
//!   2 × 4 UPDATEs. Nothing else steers the rotation: it moves only when a
//!   family is served, never by turn or pump, so neither the room each pump
//!   finds nor the order of the turns can lock one family out. The rotation
//!   and the share are per session.
//!
//! # Table walks
//!
//! The whole-table producers (the initial update, at Established or when
//! selection deferral releases the family; an export policy change; a
//! ROUTE-REFRESH) do not evaluate the table in one pass under the lock. Each
//! starts a [`TableWalk`]: a mode ([`WalkMode`]) and a cursor, the last
//! prefix visited. Nothing else: no copy of the table or of its prefixes.
//!
//! - **Order.** Ascending network address, then prefix length (the `Ord` of
//!   `Nlri`): the order of the Loc-RIB's sorted index of prefixes with a best
//!   route (`LocRib::best_prefixes_after`), which resumes after any prefix in
//!   O(log n) whatever was added or removed meanwhile. The prefix tree's own
//!   order cannot be resumed without walking it again from the start.
//! - **A step** visits the next prefixes after the cursor, in that order: it
//!   evaluates export policy for each as the table is now, updates the
//!   Adj-RIB-Out, marks the prefix in `walked` if anything is owed (below),
//!   and moves the cursor past it. Steps run from the pump (`pump.rs`), only
//!   when `walked` holds less than the walk's next share of the session's
//!   room ([`WALK_RUN`] UPDATEs) can carry, so `walked` stays a few UPDATEs'
//!   worth instead of the whole table.
//! - **What a visit owes.** Initial: the route, if export policy accepts it
//!   (the peer holds nothing yet). Refresh: the route the Adj-RIB-Out then
//!   holds, changed or not, or a withdrawal if the peer held the prefix and
//!   no longer may (RFC 2918 §4: "re-advertise to that peer the Adj-RIB-Out
//!   ..., based on its outbound route filtering policy"). Re-evaluate: what
//!   re-evaluation changed, announcement or withdrawal.
//! - **Changes during an initial walk.** Every change is marked, ahead of
//!   the cursor or behind it, so it does not wait for the walk: a route made
//!   during a dump sorts anywhere in the table, and would otherwise wait for
//!   the walk to reach it, most of a dump (measured: 2.6 s at 1M routes).
//!   A change ahead of the cursor is also recorded (`changed_ahead`), so the
//!   walk does not send the prefix again when it gets there: if the change's
//!   UPDATE is still pending it moves to `walked`, to go before End-of-RIB;
//!   if it has gone, the walk skips the prefix
//!   ([`FamilyQueue::reach_changed_ahead`]). Each prefix is sent once per
//!   change, and every prefix of the initial update before End-of-RIB.
//!   Ahead of the cursor the peer holds only what a change sent, so such a
//!   change's withdrawal is sent only if one was.
//! - **Changes during a re-evaluation or refresh.** These start only after
//!   the initial walk, when the Adj-RIB-Out is what the peer holds (or has
//!   pending), everywhere. Every change is marked as usual, ahead of the
//!   cursor or behind it. A withdrawal of a prefix the peer holds is marked
//!   by the change that removes it from the Loc-RIB, so the walk need not
//!   look for Adj-RIB-Out entries outside the Loc-RIB: there are none at a
//!   lock release, because every Loc-RIB change is propagated to every
//!   Adj-RIB-Out in the same hold (the outbound model test checks this after
//!   every step).
//! - **Follow-ups.** One pass at a time per family. A ROUTE-REFRESH or export
//!   policy change during a pass is a follow-up pass over the whole table
//!   once it ends ([`FamilyQueue::request_walk`]), never the rest of the
//!   current one: RFC 2918 §4 asks for everything again, including what this
//!   pass already sent. Several coalesce into one; a refresh covers a
//!   re-evaluation.
//!
//! # End-of-RIB
//!
//! RFC 4724 §2: End-of-RIB indicates "the completion of the initial routing
//! update after the session is established"; §4: it "MUST be sent by a BGP
//! speaker to its peer once it completes the initial routing update
//! (including the case when there is no update to send) for an address
//! family after the BGP session is established".
//!
//! Here the initial routing update is the initial walk: for each prefix in the
//! Loc-RIB when the cursor reaches it, the route export policy then gives.
//! It is complete once the walk has visited the last prefix and the session's
//! queue has accepted the UPDATE of every prefix it marked. So End-of-RIB is
//! owed once per session and family ([`EndOfRib::Due`]), when the initial walk
//! finishes, after what the walk marked; and then it goes at once: it is the
//! family's next UPDATE, ahead of any later change still pending, or the
//! session's next once there is room. A follow-up pass delays it only if it has a
//! route to send that took over from one of the initial update (below).
//!
//! The originated part of the table is complete only when the controller says
//! so (`CompleteReplay`, ADR-062). Until then a session's End-of-RIB is
//! withheld ([`FamilyQueue::awaiting_replay`]): owed, but not sent, and not
//! counted as work, so nothing spins on it. Whatever the controller sends
//! meanwhile goes out as later changes, and so does a follow-up pass.
//!
//! The replay so sent is part of the initial update, so `CompleteReplay` sets
//! a barrier on each session's queue ([`ReplayBarrier`]): End-of-RIB goes once
//! every prefix whose latest change was accepted before the call has been
//! sent, whichever part of the queue holds it, however far behind the peer
//! is, and not before. A change marked after the
//! call does not hold it back: it is not part of the table the controller
//! declared complete, and is an ordinary later update (RFC 4724 §4: the marker
//! follows "the initial routing update"); a steady stream of changes would
//! otherwise put End-of-RIB off for good.
//!
//! End-of-RIB also removes: the peer drops what it still holds from before the
//! session. So it follows ADR-101's rule for a removal as well (`overlap.rs`): it
//! waits for every announcement unsent since the initial walk began or
//! `CompleteReplay`, whichever was later. That includes a route made since that
//! took over from one of that age which was withdrawn before it was sent, and a
//! later pass that has such a route to visit. They go as walked prefixes do, in
//! the walk's share of the session.
//!
//! # Walks and later changes share the session
//!
//! A later change does not wait for a whole walk (some 11 s for 3M routes):
//! walked prefixes and later changes share the session's queue ([`Work`]).
//! While both are pending, every [`WALK_RUN`] (3) UPDATEs of walked prefixes,
//! of either family, are followed by one of later changes
//! ([`PeerQueue::walk_run`]); while only one is pending it gets all the room,
//! and the first later change after a quiet spell goes next. So a later
//! change reaches the session's queue behind at most 3 walk UPDATEs per
//! later-change UPDATE ahead of it, while the walk keeps at least three
//! quarters of the room. The share is counted in UPDATEs, across pumps, so it
//! holds however little room each pump finds. A prefix has one entry: a
//! prefix the walk marked and changed before it is sent is sent once, as the
//! Adj-RIB-Out then holds it; one changed after it is sent is a later change.
//! No prefix is sent twice for one change, or out of order.
//!
//! The later changes' turns are shared in turn with the withdrawals that wait
//! ([`Work::Waiting`]): while both are pending they alternate, one UPDATE each
//! ([`PeerQueue::waiting_next`]). A turn of the latter sends the withdrawals that
//! are free to go, packed together, or else what the first one waits for. Whose
//! turn it is, the families' rotation and the place among the withdrawals that
//! wait are all kept from one hold to the next.
//!
//! # Bounded holds
//!
//! Every pump, and the walk steps in it, stops after
//! [`HoldLimits::prefixes`] prefixes (visited by the walk plus put in UPDATEs)
//! or [`HoldLimits::time`] under the lock, whichever comes first, and asks the
//! event loop for another turn (`pump.rs`). The event loop takes the lock
//! again for it, behind anyone already queued for the lock: tokio's
//! `RwLock` is fair ("a first-in, first-out queue for the tasks awaiting the
//! lock; a read lock will not be given out until all write lock requests that
//! were queued before it have been acquired and released"). So a management
//! request waits for at most one such hold, not for a whole table.
//!
//! - **T = [`HOLD_TIME`] (2 ms).** A blocking controller's change waits for at
//!   most one hold, so a hold is a small part of its latency budget, and a
//!   lock wait of a few ms is invisible to a gRPC caller. Shorter holds would
//!   spend more of each on the event loop's own turn (taking the lock, the
//!   `select!`), for no gain a caller would see.
//! - **K = [`HOLD_PREFIXES`] (4,096).** A backstop for the clock: time is read
//!   every [`TIME_CHECK`] prefixes, and K bounds what one hold can do even if
//!   a step is unexpectedly slow per prefix. Measured in a release build
//!   (200,000 routes of 200 communities each, 10 per UPDATE, to a loopback
//!   peer), a prefix walked and sent costs about 1.1 µs, so 4,096 take some
//!   4 ms and T is the bound that applies; the longest hold was 2.05 ms. For
//!   lighter routes the two meet.
//!
//! Both are internal constants: nothing yet shows a deployment needs others.
//!
//! **How far past T a hold can run (ADR-068).** Every kind of work under the
//! lock is paced by the clock: a walk visit, a decision built from the
//! Adj-RIB-Out and grouped with its UPDATE's attributes (one unit, so the
//! attribute encoding is paced too), and each UPDATE handed to the session.
//! The clock is read at least every [`TIME_CHECK`] (16) units, and each
//! reading predicts the next: the hold ends once the time left is less than
//! the last stretch between readings took ([`HoldBudget::check`]). So a hold
//! runs past T only by as much as one stretch takes longer than the one
//! before it: at most the work between two readings, which is 16 units of
//! the costliest kind (a walk visit, 0.5 µs on average and up to 1.9 µs in
//! the slowest steps measured at 3M routes: some 30 µs), or one UPDATE handed
//! over (removing its prefixes from the pending set, about 25 ns each: some
//! 20 µs for 810 prefixes). The pump's own end (publishing metrics, the
//! Adj-RIB-Out gauge) comes after the last reading and is a few lookups.
//! Before ADR-068 the stride was 64 units, a reading ended the hold only
//! once T had passed, and a window's attribute encoding ran unpaced after
//! the last reading: 0.15–0.42 ms; release holds reached 2.42 ms.
//!
//! One cost is not per prefix: a hash table that grows moves every entry in
//! one hold. The Adj-RIB-Out is therefore sized for the table when the
//! initial walk starts, while it is still empty (`deferral.rs`); a
//! re-evaluation that grows a non-empty one still pays for that once.
//!
//! Nor may the bookkeeping of what is pending have a cost that is cheap on
//! average but not per call. A [`DirtySet`] keeps exactly one record for each
//! pending prefix, in B-trees keyed by its place (the mark order in blocks of
//! 16 `seq`s with a bitmap each, [`SeqOrder`]), so every mark, move and
//! removal acts on that record alone, and the age of the set is the first
//! record of two of them (review of #286). Before, the order lists kept a
//! stale record for every prefix sent out of order, and were rebuilt from all
//! of their records once stale ones outnumbered live ones two to one: in one
//! call, a pass over up to millions of records when a full-table set drained,
//! outside the budget. The entries table of a set that empties is sized to
//! the most that was pending, and freeing it takes time in proportion, so the
//! pump drops it off the lock ([`PeerQueue::take_pending_spare`]), as it does
//! the waiting withdrawals' (ADR-101). The counted-cost test is
//! `a_pending_set_drains_at_the_same_cost_however_many_are_pending`.
//!
//! # Bounded memory
//!
//! `walked` holds at most what one hold marks plus a few UPDATEs' worth (it
//! is refilled only below [`WALK_RUN`] UPDATEs at the last packing density),
//! not the table;
//! `changes` at most one entry per prefix of the table and of the Adj-RIB-Out.
//! The index has at most two nodes for each announcement owed, and one more for
//! one that has a part ([`ironbgp_rib::UnsentIndex`]); a withdrawal that waits has
//! one more entry. A walk's own announcements are noted instead, until something
//! asks, at most [`NOTED_MOST`](super::overlap::NOTED_MOST) of them (#706).
//! Each set's lists hold one record for each prefix it offers, and give their
//! nodes back as prefixes leave; a set that empties gives back what a burst
//! made its entries table take, freed off the lock.
//! A walk is a few words. The Loc-RIB's sorted index is shared by every
//! session (one entry per prefix with a best route).
//!
//! The pump that sends this work is in `pump.rs`; walk steps are in `walk.rs`.

use std::collections::btree_map::OccupiedEntry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use ironbgp_rib::{AdjRibOut, Owes, UnsentIndex};
use ironbgp_types::{IpAddress, Nlri};

use super::overlap::{Fault, Unsent, UnsentView, Waiting, fault};
use super::send_limit::SendLimit;

/// T: the longest a pump, walk steps included, keeps the state lock. See the
/// module documentation.
pub(crate) const HOLD_TIME: Duration = Duration::from_millis(2);

/// K: the most prefixes a pump visits (walk steps) and puts in UPDATEs, in
/// all, in one hold. See the module documentation.
pub(crate) const HOLD_PREFIXES: usize = 4_096;

/// The first ticket of the prefixes that a new session is sent early because
/// they were last originated as urgent (#789): after any ticket of a change made
/// urgent during the session. While both are pending, one urgent UPDATE in
/// [`URGENT_RUN`] + 1 is theirs ([`FamilyQueue::recent_run`]).
const RECENT: u64 = 1 << 63;
const NEW_TICKETS: std::ops::Range<u64> = 0..RECENT;
const RECENT_TICKETS: std::ops::Range<u64> = RECENT..u64::MAX;

/// How many units of work (prefixes visited by a walk, decisions built and
/// grouped, prefixes put in UPDATEs) pass between readings of the clock.
///
/// A hold can run past its time by at most the work between two readings
/// (see [`HoldBudget::check`]), so this bounds that overrun: at most
/// `TIME_CHECK` units of the costliest kind. Measured in a release build
/// (ADR-068): a walk visit costs 0.5 µs on average and 1.3–1.9 µs in the
/// slowest steps of a 3M-route table (cache misses), a decision with its
/// grouping 0.23 µs, a reading of the clock about 20 ns. At 16 the work
/// between readings is at most some 30 µs (1.5 % of [`HOLD_TIME`]) and the
/// readings cost under 0.5 % of the cheapest unit's time. At 64, as before
/// ADR-068, it was some 120 µs. A size, not a correctness bound: any value of
/// at least 1 keeps every hold finite and every pump progressing.
pub(crate) const TIME_CHECK: usize = 16;

/// [`TIME_CHECK`]; or 64, the stride before ADR-068, under
/// `Mutant::HoldCheckEvery64` (test builds only).
fn stride() -> usize {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::HoldCheckEvery64) {
        return 64;
    }
    TIME_CHECK
}

/// What one hold of the state lock may do: [`HOLD_TIME`] and
/// [`HOLD_PREFIXES`] in the daemon. Tests set others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HoldLimits {
    pub(crate) prefixes: usize,
    pub(crate) time: Duration,
}

impl HoldLimits {
    /// The daemon's: [`HOLD_PREFIXES`] and [`HOLD_TIME`].
    pub(crate) const DAEMON: Self = Self {
        prefixes: HOLD_PREFIXES,
        time: HOLD_TIME,
    };
}

impl Default for HoldLimits {
    /// [`HoldLimits::DAEMON`]. In unit tests, which call the daemon's state
    /// directly with no event loop to give a pump its next turn, by count
    /// only: an unoptimised build can take more than [`HOLD_TIME`] for what
    /// a test expects one flush to send. Tests of the bound set
    /// [`HoldLimits::DAEMON`] themselves.
    fn default() -> Self {
        #[cfg(test)]
        return Self {
            time: Duration::from_secs(3600),
            ..Self::DAEMON
        };
        #[cfg(not(test))]
        Self::DAEMON
    }
}

/// A kind of work a hold does between readings of the clock (see
/// [`hold_work`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldUnit {
    /// A prefix visited by a walk step.
    Visited = 0,
    /// A pending prefix whose decision was built from the Adj-RIB-Out.
    Decided = 1,
    /// A decision added to its UPDATE's attribute group (encoding its
    /// attributes).
    Grouped = 2,
    /// An UPDATE handed to the session.
    Sent = 3,
}

/// Notes `n` units of `unit` work done under the state lock. Nothing outside
/// test builds, where `hold_trace` records the most of each kind done
/// between two readings of the clock: the work a hold can do past its time.
#[inline]
pub(crate) fn hold_work(unit: HoldUnit, n: usize) {
    #[cfg(test)]
    hold_trace::work(unit, n);
    #[cfg(not(test))]
    let _ = (unit, n);
}

/// The clock a hold reads.
pub(crate) fn hold_now() -> Instant {
    #[cfg(test)]
    return hold_trace::now();
    #[cfg(not(test))]
    Instant::now()
}

/// Test builds' record of the work between readings of the clock, on this
/// thread, and a clock tests can move forward.
#[cfg(test)]
pub(crate) mod hold_trace {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use super::HoldUnit;

    thread_local! {
        static SINCE_READ: Cell<[usize; 4]> = const { Cell::new([0; 4]) };
        static MOST: Cell<[usize; 4]> = const { Cell::new([0; 4]) };
        static TOTAL: Cell<[usize; 4]> = const { Cell::new([0; 4]) };
        static AHEAD: Cell<Duration> = const { Cell::new(Duration::ZERO) };
        static FROZEN: Cell<Option<Instant>> = const { Cell::new(None) };
        static HELD_BACK: Cell<usize> = const { Cell::new(0) };
    }

    /// The pump's flush rule held back an UPDATE of `n` prefixes: built,
    /// then left pending, so the work of building it is done again.
    pub(crate) fn held_back(n: usize) {
        HELD_BACK.set(HELD_BACK.get() + n);
    }

    /// The prefixes held back since the last call; starts counting again.
    pub(crate) fn take_held_back() -> usize {
        HELD_BACK.replace(0)
    }

    pub(super) fn work(unit: HoldUnit, n: usize) {
        let mut since = SINCE_READ.get();
        since[unit as usize] += n;
        SINCE_READ.set(since);
        let mut most = MOST.get();
        most[unit as usize] = most[unit as usize].max(since[unit as usize]);
        MOST.set(most);
        let mut total = TOTAL.get();
        total[unit as usize] += n;
        TOTAL.set(total);
    }

    /// All units of each kind ([`HoldUnit`] as index) done since the last
    /// call; starts counting again.
    pub(crate) fn take_total() -> [usize; 4] {
        TOTAL.replace([0; 4])
    }

    /// The clock, plus however far [`advance`] has moved it; while
    /// [`freeze`] holds, only that. Each reading starts a new count of the
    /// work between readings.
    pub(super) fn now() -> Instant {
        SINCE_READ.set([0; 4]);
        FROZEN.get().unwrap_or_else(Instant::now) + AHEAD.get()
    }

    /// Stops this thread's hold clock until the guard drops: it then moves
    /// only by [`advance`], so a verdict on time sees the work a test
    /// injects, never how long the test thread ran or waited for a CPU.
    pub(crate) fn freeze() -> Frozen {
        FROZEN.set(Some(Instant::now()));
        Frozen
    }

    /// Restarts the clock [`freeze`] stopped.
    pub(crate) struct Frozen;

    impl Drop for Frozen {
        fn drop(&mut self) {
            FROZEN.set(None);
        }
    }

    /// Moves this thread's hold clock forward by `by`.
    pub(crate) fn advance(by: Duration) {
        AHEAD.set(AHEAD.get() + by);
    }

    /// The most units of each kind ([`HoldUnit`] as index) done between two
    /// readings of the clock since the last call; starts counting again.
    pub(crate) fn take_most() -> [usize; 4] {
        SINCE_READ.set([0; 4]);
        MOST.replace([0; 4])
    }
}

/// What is left of one hold's [`HoldLimits`].
///
/// The clock is read every [`TIME_CHECK`] units of work, and at a few fixed
/// points. Each reading also predicts the next: the hold is over once the
/// time left is less than the last stretch between readings took
/// ([`check`](Self::check)). So with work of steady cost a hold ends before
/// its time, not one stretch after it; it runs past its time only by as much
/// as a stretch takes longer than the one before it, at most [`TIME_CHECK`]
/// units of the costliest work or one UPDATE handed to the session.
#[derive(Debug)]
pub(crate) struct HoldBudget {
    deadline: Instant,
    left: usize,
    since_check: usize,
    spent: bool,
    /// When the clock was last read.
    read_at: Instant,
    /// How long the last stretch between two readings took.
    stretch: Duration,
}

impl HoldBudget {
    pub(crate) fn new(limits: HoldLimits) -> Self {
        let now = hold_now();
        Self {
            deadline: now
                .checked_add(limits.time)
                .unwrap_or(now + Duration::from_secs(86_400)),
            left: limits.prefixes,
            since_check: 0,
            spent: limits.prefixes == 0,
            read_at: now,
            stretch: Duration::ZERO,
        }
    }

    /// Prefixes this hold may still handle: 0 once it is spent.
    pub(crate) fn left(&self) -> usize {
        if self.spent { 0 } else { self.left }
    }

    /// Whether the hold is over: it has handled its prefixes, or its time is
    /// up (read every [`TIME_CHECK`] prefixes, and by [`check`](Self::check)).
    pub(crate) fn spent(&self) -> bool {
        self.spent
    }

    /// Counts `n` prefixes handled.
    pub(crate) fn spend(&mut self, n: usize) {
        self.left = self.left.saturating_sub(n);
        self.since_check += n;
        if self.left == 0 {
            self.spent = true;
        } else if self.since_check >= stride() {
            self.check();
        }
    }

    /// Counts `n` units of work that are not prefixes handled (building an
    /// UPDATE's decisions), so that the clock is still read every
    /// [`TIME_CHECK`] of them. Returns whether the hold is over.
    pub(crate) fn pace(&mut self, n: usize) -> bool {
        self.since_check += n;
        if self.since_check >= stride() {
            self.check();
        }
        self.spent
    }

    /// Half of what is left of this hold, prefixes and time, for a walk step
    /// that must leave the rest for sending: a step can visit nothing it need
    /// send and would otherwise spend the whole hold. One prefix cannot be
    /// halved: the step gets it if `odd`, and nothing if not. Hand it back
    /// with [`absorb`](Self::absorb).
    pub(crate) fn half(&self, odd: bool) -> Self {
        let now = hold_now();
        let left = match self.left() {
            1 => usize::from(odd),
            left => left / 2,
        };
        let deadline = now + self.deadline.saturating_duration_since(now) / 2;
        Self {
            deadline,
            left,
            since_check: 0,
            spent: left == 0 || now + self.stretch >= deadline,
            read_at: now,
            stretch: self.stretch,
        }
    }

    /// A budget of its own for the first part of this hold: as many prefixes,
    /// in half of the time, which leaves the rest for [`follow`](Self::follow).
    pub(crate) fn first_half(&self) -> Self {
        let time = self.deadline.saturating_duration_since(self.read_at) / 2;
        Self {
            deadline: self.read_at + time,
            ..*self
        }
    }

    /// The hold goes on after `first`, made by [`first_half`](Self::first_half),
    /// is done: with its own prefixes, and the time that is left.
    pub(crate) fn follow(&mut self, first: &Self) {
        self.read_at = first.read_at;
        self.check();
    }

    /// Counts what `part`, taken by [`half`](Self::half), handled.
    pub(crate) fn absorb(&mut self, part: &Self, taken: usize) {
        self.read_at = part.read_at;
        self.stretch = part.stretch;
        self.spend(taken.saturating_sub(part.left()));
        self.check();
    }

    /// Reads the clock now: the hold is over if the time left is less than
    /// the last stretch between readings took, so that the next stretch is
    /// not expected to end past the deadline.
    pub(crate) fn check(&mut self) {
        self.since_check = 0;
        let now = hold_now();
        #[cfg(test)]
        let predicted = !super::mutants::active(super::mutants::Mutant::HoldCheckUnpredicted);
        #[cfg(not(test))]
        let predicted = true;
        if predicted {
            self.stretch = now.saturating_duration_since(self.read_at);
        }
        self.read_at = now;
        if now + self.stretch >= self.deadline {
            self.spent = true;
        }
    }
}

/// One pending prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Each flag is independent of the others.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Entry {
    /// Its place in the order of first marks.
    seq: u64,
    /// Whether the peer held the prefix when it was first marked, as far as
    /// the queue knows. What is sent no longer depends on it: the Adj-RIB-Out
    /// knows exactly what the peer holds (`AdjRibOut::owed`). Read by
    /// `Mutant::OwedIgnoresPeer`, which builds UPDATEs as before.
    ///
    /// Exact for the initial dump, whose peer holds nothing. Elsewhere it may
    /// be `true` when unknown (a prefix announced for what may be the first
    /// time): withdrawing a prefix the peer does not hold changes nothing at
    /// the peer (RFC 4271 §3.1), whereas failing to withdraw one it holds
    /// leaves a stale route.
    pub(crate) was_advertised: bool,
    /// Put ahead of the rest ([`DirtySet::put_ahead`]): it is offered from
    /// `ahead`, under `ticket`, and is not in `order`.
    ahead: bool,
    /// Taken out of `order` ([`DirtySet::set_aside`]): a withdrawal that
    /// waits (ADR-101), offered from nowhere here; or, if also `ahead`, a
    /// prefix that waited and is offered again.
    aside: bool,
    /// Its change was asked for as urgent ([`DirtySet::make_urgent`]): it is
    /// offered from `urgent`, under `ticket`, or waits (ADR-101), until it is
    /// taken out of the set. Apart from `ahead`, which also holds withdrawals
    /// that have stopped waiting, urgent or not.
    urgent: bool,
    /// Its place in `ahead` or `urgent`, if it is there or, urgent, waits.
    ticket: u64,
    /// A time its owner gives it ([`DirtySet::set_time`]). For a session, if what
    /// is owed is a withdrawal, that of the step that last took
    /// the prefix out of the Adj-RIB-Out ([`FamilyQueue::clock`]).
    pub(crate) time: u64,
}

impl Entry {
    /// Whether the prefix waits ([`DirtySet::set_aside`]).
    fn is_waiting(&self) -> bool {
        self.aside && !self.ahead
    }

    /// Whether its change was asked for as urgent.
    pub(crate) fn is_urgent(&self) -> bool {
        self.urgent
    }

    /// Whether it is in `order`: neither put ahead, nor set aside, nor urgent.
    fn in_order(&self) -> bool {
        !self.ahead && !self.aside && !self.urgent
    }
}

/// When pending prefixes were last asked for as a single or an urgent change,
/// by the `seq` of their entries: for how long the oldest has waited (ADR-126).
/// Apart from [`Entry`], which every prefix of a table has while it is pending.
#[derive(Debug, Default)]
struct Hurried {
    since: BTreeMap<u64, Instant>,
    oldest_first: BTreeSet<(Instant, u64)>,
}

impl Hurried {
    /// The entry `seq` waits since `at`, unless it does already.
    fn add(&mut self, seq: u64, at: Instant) {
        if let std::collections::btree_map::Entry::Vacant(e) = self.since.entry(seq) {
            e.insert(at);
            self.oldest_first.insert((at, seq));
        }
    }

    fn remove(&mut self, seq: u64) -> Option<Instant> {
        let at = self.since.remove(&seq)?;
        self.oldest_first.remove(&(at, seq));
        Some(at)
    }
}

/// Notes `n` records of a [`DirtySet`] looked at, or `n` entries' room freed,
/// under the state lock. Nothing outside test builds, where `pending_trace`
/// counts them.
#[inline]
fn examined(n: usize) {
    #[cfg(test)]
    pending_trace::examined(n);
    #[cfg(not(test))]
    let _ = n;
}

/// Test builds' count of the work a [`DirtySet`] does that could grow with
/// what is pending, on this thread: records of its lists looked at, and the
/// room of an entries table freed in place.
#[cfg(test)]
pub(crate) mod pending_trace {
    use std::cell::Cell;

    thread_local! {
        static EXAMINED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn examined(n: usize) {
        EXAMINED.set(EXAMINED.get() + n);
    }

    /// The work counted since the last call; starts counting again.
    pub(crate) fn take() -> usize {
        EXAMINED.replace(0)
    }
}

/// The storage of pending sets that emptied: entries tables sized to the most
/// that was pending at once, so that freeing them takes time in proportion
/// (`GrowingMap::remove` keeps its segments). Nothing reads them.
#[derive(Debug)]
pub(crate) struct PendingStorage<A: IpAddress>(
    Vec<ironbgp_rib::growing::GrowingMap<Nlri<A>, Entry>>,
);

impl<A: IpAddress> Default for PendingStorage<A> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<A: IpAddress> PendingStorage<A> {
    /// How many segments the storage has: each holds at most
    /// `SEGMENT_ENTRIES` entries.
    #[cfg(test)]
    pub(crate) fn segments(&self) -> usize {
        self.0
            .iter()
            .map(ironbgp_rib::growing::GrowingMap::segments)
            .sum()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn append(&mut self, other: Self) {
        self.0.extend(other.0);
    }
}

/// See [`PeerQueue::take_pending_spare`].
pub(crate) type PendingSpare = (PendingStorage<Ipv4Addr>, PendingStorage<Ipv6Addr>);

/// How many consecutive `seq`s one block of a [`SeqOrder`] covers.
const BLOCK: u64 = 16;
/// [`BLOCK`], as a length.
const BLOCK_LEN: usize = 16;
const _: () = assert!(BLOCK_LEN as u64 == BLOCK);

/// Consecutive `seq`s and their prefixes, and which of them are present.
#[derive(Debug, Clone)]
struct Block<A: IpAddress> {
    /// Bit `i` is set if `seq` `key * BLOCK + i` is present.
    live: u16,
    /// The prefix of each present `seq`; the others hold any prefix.
    nlris: [Nlri<A>; BLOCK_LEN],
}

/// A set of `(seq, prefix)` records in `seq` order, exactly one for each,
/// for [`DirtySet::order`]: a B-tree of blocks of [`BLOCK`] consecutive
/// `seq`s, each with a bitmap of those present. Marks take ascending `seq`s,
/// so a mark fills the last block, and the B-tree changes once a block; the
/// pump removes from the front, which is found without a search. Each insert,
/// removal or first look touches one block, whatever the number present, and
/// a block is freed as soon as it empties. A scan skips absent `seq`s a word
/// at a time. A block holds at least one record, so the storage is at most
/// [`BLOCK`] slots a record, and close to one when the records are dense, as
/// in a dump.
#[derive(Debug)]
struct SeqOrder<A: IpAddress> {
    blocks: BTreeMap<u64, Block<A>>,
    len: usize,
}

impl<A: IpAddress> Default for SeqOrder<A> {
    fn default() -> Self {
        Self {
            blocks: BTreeMap::new(),
            len: 0,
        }
    }
}

impl<A: IpAddress> SeqOrder<A> {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[allow(clippy::cast_possible_truncation)] // below `BLOCK`
    fn split(seq: u64) -> (u64, u32) {
        (seq / BLOCK, (seq % BLOCK) as u32)
    }

    /// Adds `seq`, which is not present and higher than any present so far
    /// (or in a block still present).
    fn insert(&mut self, seq: u64, nlri: Nlri<A>) {
        let (key, bit) = Self::split(seq);
        self.len += 1;
        if let Some(mut last) = self.blocks.last_entry()
            && *last.key() == key
        {
            let block = last.get_mut();
            block.live |= 1 << bit;
            block.nlris[bit as usize] = nlri;
            return;
        }
        let mut block = Block {
            live: 1 << bit,
            nlris: [nlri; BLOCK_LEN],
        };
        block.nlris[bit as usize] = nlri;
        self.blocks.insert(key, block);
    }

    /// Removes `seq`, which is present.
    fn remove(&mut self, seq: u64) {
        let (key, bit) = Self::split(seq);
        // The pump sends from the front: found without comparing keys.
        let front = self
            .blocks
            .first_key_value()
            .is_some_and(|(&k, _)| k == key);
        let block = if front {
            self.blocks.first_entry().map(OccupiedEntry::into_mut)
        } else {
            self.blocks.get_mut(&key)
        };
        let Some(block) = block else {
            debug_assert!(false, "seq {seq} is not present");
            return;
        };
        block.live &= !(1 << bit);
        if block.live == 0 {
            if front {
                self.blocks.pop_first();
            } else {
                self.blocks.remove(&key);
            }
        }
        self.len -= 1;
    }

    /// The lowest `seq` present.
    fn first(&self) -> Option<u64> {
        let (key, block) = self.blocks.first_key_value()?;
        Some(key * BLOCK + u64::from(block.live.trailing_zeros()))
    }

    /// The lowest `seq` present that is at least `from`.
    fn first_from(&self, from: u64) -> Option<u64> {
        let (first, bit) = Self::split(from);
        self.blocks.range(first..).find_map(|(&key, block)| {
            let live = if key == first {
                block.live & (u16::MAX << bit)
            } else {
                block.live
            };
            (live != 0).then(|| key * BLOCK + u64::from(live.trailing_zeros()))
        })
    }

    /// The records, in `seq` order, of `seq`s below `before` if it is given.
    fn iter_before(&self, before: Option<u64>) -> impl Iterator<Item = (u64, Nlri<A>)> + '_ {
        self.blocks
            .iter()
            .flat_map(|(&key, block)| {
                let mut live = block.live;
                std::iter::from_fn(move || {
                    if live == 0 {
                        return None;
                    }
                    let bit = live.trailing_zeros();
                    live &= live - 1;
                    Some((key * BLOCK + u64::from(bit), block.nlris[bit as usize]))
                })
            })
            .take_while(move |&(seq, _)| before.is_none_or(|b| seq < b))
    }
}

/// The prefixes of one family whose state at the peer may differ from the
/// Adj-RIB-Out. See the module documentation.
///
/// Each pending prefix has exactly one record in one of the three lists below,
/// by what it is, and every change moves or removes that record by its key: so
/// no list holds stale records, none needs compacting, and no call looks at
/// more than a few records, however many are pending. The lists are B-trees
/// (`order` of blocks of records), which free their nodes as records leave;
/// only the entries table is sized to
/// the most that was pending, and is handed to the pump to free off the lock
/// once the set empties ([`take_spare`](Self::take_spare)).
#[derive(Debug)]
pub(crate) struct DirtySet<A: IpAddress> {
    /// Since when the single and urgent changes among the entries have been
    /// pending as such ([`hurry`](Self::hurry)).
    hurried: Hurried,
    /// The prefixes offered in the order first marked, by `seq`: every entry
    /// neither put ahead nor set aside.
    order: SeqOrder<A>,
    /// The prefixes put ahead of the order ([`put_ahead`](Self::put_ahead),
    /// [`offer_again`](Self::offer_again)), by their `ticket`: in the order
    /// they were put there, offered before anything in `order`. Each keeps
    /// its `seq`, which `apart` lists, so what reads the age of the set
    /// (`oldest_seq`, the replay barrier) sees it where it was first marked.
    ahead: BTreeMap<u64, Nlri<A>>,
    next_ticket: u64,
    /// The urgent prefixes ([`make_urgent`](Self::make_urgent)) that do not
    /// wait, by their `ticket`, which [`FamilyQueue::next_urgent`] gives, so
    /// that the order holds across the family's two sets. Offered by
    /// [`urgent_before`](Self::urgent_before) only.
    urgent: BTreeMap<u64, Nlri<A>>,
    entries: ironbgp_rib::growing::GrowingMap<Nlri<A>, Entry>,
    /// The `seq` of every entry not in `order` (put ahead or set aside): so
    /// that a search of `order` never passes many that wait, but they are
    /// still part of the age of the set.
    apart: BTreeSet<u64>,
    /// How many entries wait.
    waiting: usize,
    next_seq: u64,
    /// When marks were made: the first `seq` of each batch, and its time. For
    /// the age of the oldest pending prefix without a time per prefix.
    marked_at: VecDeque<(u64, Instant)>,
    /// What emptied sets left, for the pump to drop off the state lock.
    spare: PendingStorage<A>,
    /// The longest the order list has been: what one window search may have
    /// to look through (tests' measure of the work per pump).
    #[cfg(test)]
    pub(crate) peak_order: usize,
}

impl<A: IpAddress> Default for DirtySet<A> {
    fn default() -> Self {
        Self {
            hurried: Hurried::default(),
            order: SeqOrder::default(),
            ahead: BTreeMap::new(),
            next_ticket: 0,
            urgent: BTreeMap::new(),
            entries: ironbgp_rib::growing::GrowingMap::new(),
            apart: BTreeSet::new(),
            waiting: 0,
            next_seq: 0,
            marked_at: VecDeque::new(),
            spare: PendingStorage::default(),
            #[cfg(test)]
            peak_order: 0,
        }
    }
}

impl<A: IpAddress> DirtySet<A> {
    /// Notes that the marks that follow were made at `now`.
    pub(crate) fn begin_batch(&mut self, now: Instant) {
        if self
            .marked_at
            .back()
            .is_none_or(|&(seq, _)| seq != self.next_seq)
        {
            if let Some(last) = self.marked_at.len().checked_sub(1) {
                self.drop_if_empty(last);
            }
            self.marked_at.push_back((self.next_seq, now));
        }
    }

    /// Marks `nlri` as pending. A prefix already pending keeps its place and
    /// its `was_advertised`: the peer has been sent nothing for it since.
    pub(crate) fn mark(&mut self, nlri: Nlri<A>, was_advertised: bool) {
        if self.entries.contains_key(&nlri) {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.marked_at.is_empty() {
            // A caller that did not begin a batch; rare, so `now` is cheap.
            self.marked_at.push_back((seq, Instant::now()));
        }
        self.entries.insert(
            nlri,
            Entry {
                seq,
                was_advertised,
                ahead: false,
                aside: false,
                urgent: false,
                ticket: 0,
                time: 0,
            },
        );
        self.order.insert(seq, nlri);
        examined(1);
        #[cfg(test)]
        {
            self.peak_order = self.peak_order.max(self.order.len());
        }
    }

    /// `nlri`, if it is pending, was asked for at `at` as a change that is not to
    /// wait. Until it is taken out it counts for
    /// [`hurried_since`](Self::hurried_since), from the first such call.
    pub(crate) fn hurry(&mut self, nlri: &Nlri<A>, at: Instant) {
        if let Some(entry) = self.entries.get(nlri) {
            self.hurried.add(entry.seq, at);
        }
    }

    /// `nlri` is not timed any more, if it was.
    fn unhurry(&mut self, nlri: &Nlri<A>) {
        if let Some(entry) = self.entries.get(nlri) {
            self.hurried.remove(entry.seq);
        }
    }

    /// Since when the oldest prefix that is not to wait has been pending.
    pub(crate) fn hurried_since(&self) -> Option<Instant> {
        self.hurried.oldest_first.first().map(|&(at, _)| at)
    }

    /// Moves `nlri`, if it is pending, ahead of every prefix not put ahead:
    /// it is offered next, after only what was put ahead before it. Its
    /// `seq` and `was_advertised` do not change. A prefix not pending is left
    /// alone: it has been sent, or none is owed.
    ///
    /// Each prefix is pending once, and its UPDATE is built from the
    /// Adj-RIB-Out when it is sent, so sending it earlier sends the same
    /// state, the latest; what changes is only the order between prefixes.
    /// RFC 4271 §9.2 requires that "All newly installed routes and all newly
    /// unfeasible routes for which there is no replacement route SHALL be
    /// advertised to its peers by means of an UPDATE message", and nothing in
    /// it orders the UPDATEs of different prefixes; §3.1's replacement rule
    /// is per prefix. MRAI (§9.2.1.1) is applied before a prefix is marked,
    /// so going ahead does not bypass it.
    pub(crate) fn put_ahead(&mut self, nlri: &Nlri<A>) {
        let Some(entry) = self.entries.get_mut(nlri) else {
            return;
        };
        if !entry.in_order() {
            return;
        }
        self.order.remove(entry.seq);
        self.apart.insert(entry.seq);
        entry.ahead = true;
        entry.ticket = self.next_ticket;
        self.next_ticket += 1;
        self.ahead.insert(entry.ticket, *nlri);
        examined(1);
    }

    /// `nlri`, if it is pending, is urgent from now until it is taken out: it
    /// is offered with the urgent prefixes, in the order of their tickets, and
    /// not with the rest. A prefix urgent already keeps its ticket, unless
    /// `ticket` is an earlier one ([`RECENT`]). Its `seq` does not change, as
    /// in [`put_ahead`](Self::put_ahead).
    pub(crate) fn make_urgent(&mut self, nlri: &Nlri<A>, ticket: u64) {
        let Some(entry) = self.entries.get_mut(nlri) else {
            return;
        };
        if entry.urgent {
            if ticket < entry.ticket {
                if !entry.is_waiting() {
                    self.urgent.remove(&entry.ticket);
                    self.urgent.insert(ticket, *nlri);
                }
                entry.ticket = ticket;
            }
            return;
        }
        if entry.in_order() {
            self.order.remove(entry.seq);
            self.apart.insert(entry.seq);
        } else if entry.ahead {
            self.ahead.remove(&entry.ticket);
        }
        examined(1);
        let waits = entry.is_waiting();
        entry.ahead = false;
        entry.aside = waits;
        entry.urgent = true;
        entry.ticket = ticket;
        if !waits {
            self.urgent.insert(ticket, *nlri);
        }
    }

    /// `Mutant::UrgentDemotedByOrdinary`: `nlri` is ordinary from now on.
    #[cfg(test)]
    fn demote(&mut self, nlri: &Nlri<A>) {
        if let Some(entry) = self.entries.get_mut(nlri)
            && entry.urgent
            && !entry.is_waiting()
        {
            entry.urgent = false;
            self.urgent.remove(&entry.ticket);
            self.apart.remove(&entry.seq);
            self.order.insert(entry.seq, *nlri);
        }
    }

    /// `nlri`, if it is pending, is a withdrawal that waits (ADR-101): it is
    /// not offered any more, but keeps its entry and its `seq`.
    pub(crate) fn set_aside(&mut self, nlri: &Nlri<A>) {
        let Some(entry) = self.entries.get_mut(nlri) else {
            return;
        };
        if entry.is_waiting() {
            return;
        }
        if entry.urgent {
            self.urgent.remove(&entry.ticket);
        } else if entry.ahead {
            self.ahead.remove(&entry.ticket);
        } else {
            self.order.remove(entry.seq);
            self.apart.insert(entry.seq);
        }
        examined(1);
        entry.ahead = false;
        entry.aside = true;
        self.waiting += 1;
    }

    /// `nlri`, if it waits, does not any more. It is offered ahead of the
    /// rest: it had its place among them long ago. An urgent one is offered
    /// at its old place among the urgent.
    pub(crate) fn offer_again(&mut self, nlri: &Nlri<A>) {
        if let Some(entry) = self.entries.get_mut(nlri)
            && entry.is_waiting()
        {
            if entry.urgent {
                entry.aside = false;
                self.urgent.insert(entry.ticket, *nlri);
                examined(1);
                self.waiting -= 1;
                return;
            }
            #[cfg(test)]
            if super::mutants::active(super::mutants::Mutant::LaneItemTwice) {
                // As before #700: a second item for the entry, as when the
                // one it had before it waited turned live again.
                self.ahead.insert(self.next_ticket, *nlri);
                self.next_ticket += 1;
            }
            entry.ahead = true;
            entry.ticket = self.next_ticket;
            self.next_ticket += 1;
            self.ahead.insert(entry.ticket, *nlri);
            examined(1);
            self.waiting -= 1;
        }
    }

    /// Takes `nlri` out: its UPDATE was accepted, or none is owed.
    pub(crate) fn remove(&mut self, nlri: &Nlri<A>) -> Option<Entry> {
        let entry = self.entries.remove(nlri)?;
        examined(1);
        self.hurried.remove(entry.seq);
        if entry.in_order() {
            self.order.remove(entry.seq);
        } else {
            self.apart.remove(&entry.seq);
            if entry.is_waiting() {
                self.waiting -= 1;
            } else if entry.urgent {
                self.urgent.remove(&entry.ticket);
            } else {
                self.ahead.remove(&entry.ticket);
            }
        }
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::PendingRebuiltOnDrain)
            && self.entries.len().is_power_of_two()
        {
            // As before: the order rebuilt from every record once it had
            // drained enough.
            let order = std::mem::take(&mut self.order);
            examined(order.len());
            for (seq, nlri) in order.iter_before(None) {
                self.order.insert(seq, nlri);
            }
        }
        if self.entries.is_empty() {
            self.release();
        }
        Some(entry)
    }

    /// Takes `nlri` out, for which nothing is owed any more though no UPDATE
    /// went, and its batch's checkpoint if nothing else of the batch is
    /// pending. [`trim_front`](Self::trim_front) drops only those before the
    /// oldest prefix, which may stay for as long as the session has no room.
    fn settle(&mut self, nlri: &Nlri<A>) {
        let Some(entry) = self.remove(nlri) else {
            return;
        };
        let after = self.marked_at.partition_point(|&(seq, _)| seq <= entry.seq);
        // Not the last, which the marks that follow may belong to.
        if after > 0 && after < self.marked_at.len() {
            self.drop_if_empty(after - 1);
        }
    }

    /// Drops the batch checkpoint `at` if nothing it covers is pending.
    fn drop_if_empty(&mut self, at: usize) {
        let from = self.marked_at[at].0;
        let end = self
            .marked_at
            .get(at + 1)
            .map_or(self.next_seq, |&(seq, _)| seq);
        examined(1);
        let offered = self.order.first_from(from).is_some_and(|seq| seq < end);
        if !offered && self.apart.range(from..end).next().is_none() {
            self.marked_at.remove(at);
        }
    }

    /// Nothing is pending: the lists are empty, their nodes freed one by one
    /// as their records left. Gives back the entries table a large burst left
    /// behind (a hash table keeps its room when emptied: 61 B per prefix of a
    /// 3M-route table, kept for the session's life, before the walk), but not
    /// here, under the state lock, where freeing it takes time in proportion
    /// to its size: a table of one segment is kept for reuse, a larger one
    /// goes to the pump, which drops it off the lock
    /// ([`PeerQueue::take_pending_spare`]).
    fn release(&mut self) {
        const KEEP: usize = 1024;
        debug_assert!(self.order.is_empty() && self.ahead.is_empty());
        debug_assert!(self.urgent.is_empty() && self.apart.is_empty());
        debug_assert!(self.hurried.since.is_empty() && self.hurried.oldest_first.is_empty());
        self.marked_at.clear();
        if self.marked_at.capacity() > KEEP {
            self.marked_at = VecDeque::new();
        }
        // Not `capacity`, which counts only the room deleted slots left.
        if self.entries.segments() > 1 {
            let entries = std::mem::take(&mut self.entries);
            #[cfg(test)]
            if super::mutants::active(super::mutants::Mutant::PendingDroppedInPlace) {
                examined(entries.segments() * ironbgp_rib::growing::SEGMENT_ENTRIES);
                drop(entries);
                return;
            }
            self.spare.0.push(entries);
        }
    }

    #[cfg(test)]
    pub(crate) fn checkpoints(&self) -> usize {
        self.marked_at.len()
    }

    /// What emptied sets left, to be dropped outside any lock.
    pub(crate) fn take_spare(&mut self) -> PendingStorage<A> {
        std::mem::take(&mut self.spare)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// How many prefixes are offered: those pending that neither wait nor are
    /// urgent.
    pub(crate) fn offered(&self) -> usize {
        self.entries.len() - self.waiting - self.urgent.len()
    }

    /// The urgent prefixes that do not wait, by their tickets, with their
    /// entries: those whose ticket is in `tickets`, and that were marked before
    /// `before` if it is given.
    pub(crate) fn urgent_before(
        &self,
        tickets: std::ops::Range<u64>,
        before: Option<u64>,
    ) -> impl Iterator<Item = (Nlri<A>, Entry)> + '_ {
        self.urgent
            .range(tickets)
            .map(|(_, nlri)| nlri)
            .filter_map(|nlri| self.entries.get(nlri).map(|e| (*nlri, *e)))
            .filter(move |(_, e)| before.is_none_or(|b| e.seq < b))
    }

    pub(crate) fn contains(&self, nlri: &Nlri<A>) -> bool {
        self.entries.contains_key(nlri)
    }

    /// The `seq` `nlri` was marked with, if it is pending.
    pub(crate) fn seq_of(&self, nlri: &Nlri<A>) -> Option<u64> {
        self.entries.get(nlri).map(|e| e.seq)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The `seq` the next new mark gets: every prefix marked so far has a
    /// lower one.
    pub(crate) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Drops the batch checkpoints before the one that covers the oldest
    /// pending prefix: found by a binary search, and dropped at once, however
    /// many batches went since the last call.
    pub(crate) fn trim_front(&mut self) {
        let Some(front) = self.peek_oldest_seq() else {
            self.marked_at.clear();
            return;
        };
        // Keep the checkpoint that covers `front`: the last at or before it.
        let after = self.marked_at.partition_point(|&(seq, _)| seq <= front);
        examined(1);
        self.marked_at.drain(..after.saturating_sub(1));
    }

    /// The lowest `seq` still pending.
    pub(crate) fn oldest_seq(&mut self) -> Option<u64> {
        self.trim_front();
        self.peek_oldest_seq()
    }

    /// [`oldest_seq`](Self::oldest_seq) without changing anything, for a
    /// reader that holds the state lock shared. The first record of two
    /// lists.
    pub(crate) fn peek_oldest_seq(&self) -> Option<u64> {
        let offered = self.order.first();
        offered.into_iter().chain(self.apart.first().copied()).min()
    }

    /// Gives `nlri`, if it is pending, a time ([`Entry::time`]).
    pub(crate) fn set_time(&mut self, nlri: &Nlri<A>, time: u64) {
        if let Some(entry) = self.entries.get_mut(nlri) {
            entry.time = time;
        }
    }

    /// `nlri`'s entry, if it is pending.
    pub(crate) fn entry(&self, nlri: &Nlri<A>) -> Option<Entry> {
        self.entries.get(nlri).copied()
    }

    /// When the oldest pending prefix was marked.
    pub(crate) fn oldest_marked_at(&mut self) -> Option<Instant> {
        self.trim_front();
        if self.entries.is_empty() {
            return None;
        }
        self.marked_at.front().map(|&(_, at)| at)
    }

    /// Up to `n` pending prefixes, oldest first, with their entries. They stay
    /// pending.
    #[cfg(test)]
    pub(crate) fn window(&mut self, n: usize) -> Vec<(Nlri<A>, Entry)> {
        self.window_before(n, None)
    }

    /// The pending prefixes, oldest first, with their entries, of those
    /// marked before `before` if it is given, as an iterator: a caller that
    /// reads them in paced steps pays for each lookup in its step, not for a
    /// whole window before its first (ADR-068).
    pub(crate) fn pending_before(
        &mut self,
        before: Option<u64>,
    ) -> impl Iterator<Item = (Nlri<A>, Entry)> + '_ {
        self.trim_front();
        self.offered_before(before)
    }

    /// [`pending_before`](Self::pending_before) without dropping the batch
    /// times first ([`trim_front`](Self::trim_front)).
    pub(crate) fn offered_before(
        &self,
        before: Option<u64>,
    ) -> impl Iterator<Item = (Nlri<A>, Entry)> + '_ {
        let entries = &self.entries;
        let lookup = move |nlri: &Nlri<A>| {
            let entry = entries.get(nlri).copied();
            debug_assert!(entry.is_some(), "a record without an entry");
            entry.map(|e| (*nlri, e))
        };
        let ahead = self
            .ahead
            .values()
            .filter_map(lookup)
            .filter(move |(_, e)| before.is_none_or(|b| e.seq < b));
        let rest = self
            .order
            .iter_before(before)
            .filter_map(move |(_, nlri)| lookup(&nlri));
        ahead.chain(rest)
    }

    /// Up to `n` pending prefixes, oldest first, with their entries, of those
    /// marked before `before` if it is given. They stay pending.
    #[cfg(test)]
    pub(crate) fn window_before(&mut self, n: usize, before: Option<u64>) -> Vec<(Nlri<A>, Entry)> {
        self.pending_before(before).take(n).collect()
    }

    /// How many records the lists hold: exactly one for each prefix offered.
    #[cfg(test)]
    pub(crate) fn order_len(&self) -> usize {
        self.order.len() + self.ahead.len() + self.urgent.len()
    }
}

/// Where a session is with one family's End-of-RIB (RFC 4724 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndOfRib {
    /// The initial walk has not finished yet, or never started (the family
    /// may be deferred, RFC 4724 §4.1, or not negotiated).
    NotDue,
    /// Owed once no prefix the walk marked before `seq` is pending: the
    /// initial walk finished, having marked every prefix with a lower one.
    Due {
        after: u64,
    },
    Sent,
}

/// Where a session is with one family's End-of-RIB, as a reader sees it:
/// [`EndOfRib`] and what holds it back ([`FamilyQueue::end_of_rib_status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndOfRibStatus {
    /// The initial walk has not finished, or not started (the family is
    /// deferred, RFC 4724 §4.1).
    NotDue,
    /// The initial walk has finished; End-of-RIB waits for `CompleteReplay`
    /// (ADR-062).
    AwaitingReplay,
    /// `CompleteReplay` was called; End-of-RIB waits for what was owed
    /// before it ([`ReplayBarrier`]).
    ReplayBarrier,
    /// What the initial walk marked is not all sent yet, or a route that takes
    /// over from one of the initial update is not (ADR-101).
    InitialUpdate,
    /// It goes with the next pump.
    Ready,
    Sent,
}

/// A pass over the table that will visit a prefix
/// ([`FamilyQueue::revisits`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Revisit {
    /// The walk under way has yet to reach it.
    Walk(WalkMode),
    /// The walk under way will not reach it, or has passed it, and a
    /// follow-up pass over the whole table is queued behind it.
    FollowUp(WalkMode),
}

/// Which of a family's pending prefixes: while both are pending, those a
/// walk marked and later changes are served in turn
/// ([`PeerQueue::walk_run`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    /// What a walk marked ([`FamilyQueue::walked`]): the initial update, or a
    /// refresh or re-evaluation pass.
    Walk,
    /// Changes made outside a walk ([`FamilyQueue::changes`]).
    Later,
    /// Withdrawals that wait, and what they wait for
    /// ([`FamilyQueue::waiting`], ADR-101).
    Waiting,
    /// Changes asked for as urgent, of either set
    /// ([`FamilyQueue::make_urgent`]).
    Urgent,
    /// Urgent withdrawals that wait, and what they wait for, urgent or not
    /// ([`FamilyQueue::urgent_waiting`]).
    UrgentWaiting,
}

impl Work {
    /// How many kinds there are.
    const KINDS: usize = 5;

    /// Whether it is served in the turns of the withdrawals that wait
    /// ([`FamilyQueue::waiting_turn`]).
    pub(crate) fn is_waiting(self) -> bool {
        matches!(self, Self::Waiting | Self::UrgentWaiting)
    }
}

/// What a pass over the table is for. A follow-up pass is the larger of
/// those asked for: a refresh re-evaluates as it goes, so it covers a
/// re-evaluation too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WalkMode {
    /// The initial update (RFC 4724 §2; RFC 4271 §9.1.3): every route export
    /// policy accepts, to a peer that holds nothing. Its End-of-RIB follows
    /// it.
    Initial,
    /// The export policy changed: re-evaluates every prefix and sends what
    /// changed.
    Reevaluate,
    /// ROUTE-REFRESH (RFC 2918 §4): re-evaluates every prefix and re-sends
    /// what the Adj-RIB-Out then holds, changed or not, and the withdrawal of
    /// anything the peer held that it no longer does.
    Refresh,
}

/// A pass over one family's Loc-RIB, resumed where it stopped. See the
/// module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TableWalk<A: IpAddress> {
    pub(crate) mode: WalkMode,
    /// The last prefix visited, in canonical form; `None` before the first.
    /// The walk resumes with the first prefix of the table after it.
    pub(crate) cursor: Option<Nlri<A>>,
    /// The last prefix of the table when the walk began (`None` if it was
    /// empty): the walk ends after it. A prefix that sorts after it is not
    /// the walk's, whenever it is added: it is a later change.
    pub(crate) end: Option<Nlri<A>>,
    /// Prefixes visited so far, for the progress metrics.
    pub(crate) walked: usize,
    /// When the walk was asked for ([`FamilyQueue::clock`]): what it has yet
    /// to reach is unsent since then (ADR-101).
    pub(crate) since: u64,
}

impl<A: IpAddress> TableWalk<A> {
    /// A walk over the table whose last prefix is now `end`, asked for at
    /// `since`.
    pub(crate) fn new(mode: WalkMode, end: Option<Nlri<A>>, since: u64) -> Self {
        Self {
            mode,
            cursor: None,
            end: end.map(Nlri::masked),
            walked: 0,
            since,
        }
    }

    /// Whether the walk has yet to visit `nlri` (any spelling of it): it sorts
    /// after the cursor, and not after the end.
    pub(crate) fn is_ahead(&self, nlri: Nlri<A>) -> bool {
        let nlri = nlri.masked();
        self.cursor.is_none_or(|cursor| nlri > cursor) && self.end.is_some_and(|end| nlri <= end)
    }

    /// Whether `nlri` is in the walk's range, visited or not.
    pub(crate) fn covers(&self, nlri: Nlri<A>) -> bool {
        self.end.is_some_and(|end| nlri.masked() <= end)
    }
}

/// What a [`FamilyQueue`] owed when `CompleteReplay` released its
/// End-of-RIB (ADR-062). The invariant: End-of-RIB is never sent while a
/// prefix whose latest change was accepted before the call is unsent,
/// through any path. [`FamilyQueue::owes_before_replay_barrier`] is its one
/// check.
///
/// These are every place in a session's queue where an unsent prefix can
/// wait, and how the barrier covers each. A new one must be added here, or
/// End-of-RIB can overtake what it holds.
/// - `changes`, changes from outside a walk: those marked before the call
///   (`seq` below `changes`).
/// - A walk under way or queued (`walk`, `follow_up`), the initial walk or a
///   follow-up (export policy re-evaluation, ROUTE-REFRESH): a pass asked for
///   before the call owes every prefix of its range it has yet to visit, so
///   End-of-RIB waits until those passes (`walks`) have ended. A prefix such
///   a pass reaches while it is pending as a later change is moved into
///   `walked` ([`FamilyQueue::mark_walked`]), so it is covered too.
/// - `walked`, what those walks found owed: those marked before the last of
///   them ended (`seq` below `walked`, taken then). A change to a prefix
///   already here is absorbed into its entry (`mark_change`), which keeps
///   its `seq`, so it is covered.
///
/// `changed_ahead` holds no unsent prefix of its own: it indexes `changes`.
/// Outside the queue, the coalescing buffers are marked into `changes` before
/// the barrier is taken (`DaemonState::release_end_of_rib`), and a route held
/// back by MRAI is one the peer already has from this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayBarrier {
    /// Passes asked for before the call that have yet to end.
    walks: u8,
    /// `walked.next_seq()` when the last of them ended (or at the call, if
    /// none was under way). Meaningless while `walks > 0`.
    walked: u64,
    /// `changes.next_seq()` at the call.
    changes: u64,
}

/// Negative control: `Mutant::EndOfRibIgnoresBarrier` (test builds only).
fn barrier_ignored() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::EndOfRibIgnoresBarrier);
    #[cfg(not(test))]
    false
}

/// One family's share of a [`PeerQueue`].
#[derive(Debug)]
pub(crate) struct FamilyQueue<A: IpAddress> {
    /// Prefixes a walk found owed, not yet sent.
    pub(crate) walked: DirtySet<A>,
    /// Prefixes changed outside a walk, not yet sent.
    pub(crate) changes: DirtySet<A>,
    /// The pass under way, if any.
    pub(crate) walk: Option<TableWalk<A>>,
    /// The pass to start once this one ends: a ROUTE-REFRESH or an export
    /// policy change that came during it.
    pub(crate) follow_up: Option<WalkMode>,
    /// When the follow-up was first asked for ([`clock`](Self::clock)).
    /// Meaningless while there is none.
    pub(crate) follow_up_since: u64,
    /// The time, for the order of changes to overlapping routes (ADR-101): a
    /// count of steps. Everything marked from one set of buffers is one step
    /// ([`apply`](Self::apply)), and so is each walk asked for.
    pub(crate) clock: u64,
    /// The time of End-of-RIB as a removal (ADR-101): the later of when the
    /// initial walk began and `CompleteReplay` ([`clock`](Self::clock)).
    pub(crate) end_of_rib_at: u64,
    /// When the export policy last changed, which began a re-evaluation
    /// ([`clock`](Self::clock)).
    pub(crate) policy_at: u64,
    /// The announcements owed, each with since when, for [`super::overlap`].
    /// Exactly the prefixes for which `AdjRibOut::owes` says so, whenever the
    /// coalescing buffers have been applied: in the index, or noted by a walk
    /// and taken in when anything asks ([`Unsent`]).
    pub(crate) unsent: Unsent<A>,
    /// The withdrawals that wait for overlapping announcements, taking turns.
    pub(crate) waiting: Waiting<A>,
    /// Those of them that are urgent, which take turns of their own. A
    /// withdrawal is in one of the two.
    pub(crate) urgent_waiting: Waiting<A>,
    /// The ticket of the next prefix made urgent.
    next_urgent: u64,
    /// Prefixes whose urgent change MRAI holds back (RFC 4271 §9.2.1.1): not
    /// pending, as nothing may be sent yet, and urgent again once the change
    /// is released ([`make_urgent`](Self::make_urgent)). And those whose single
    /// change it holds back (`false`), which is timed from its release.
    urgent_held: ironbgp_rib::growing::GrowingMap<Nlri<A>, bool>,
    /// What the initial walk has yet to visit of the prefixes last originated
    /// as urgent ([`recent_urgent`](super::recent_urgent)), which it visits
    /// before their place in the table. Empty once the walk has ended.
    pub(crate) recent: super::recent_urgent::Unvisited,
    /// What the session has yet to visit of the prefixes last withdrawn as
    /// urgent, which the peer may hold stale. Empty for a peer that holds none,
    /// and once End-of-RIB is sent. Not when the walk ends: End-of-RIB may await
    /// the replay long after (ADR-062).
    pub(crate) recent_withdrawn: super::recent_urgent::Unvisited,
    /// UPDATEs of changes made urgent in this session, since the last with one
    /// of the prefixes sent early: after [`URGENT_RUN`], one of these is next.
    /// Without that, changes made urgent without a pause would keep them from
    /// the peer, and End-of-RIB, which waits for them.
    recent_run: usize,
    /// Changes whenever a pass begins or takes an earlier time: what there is
    /// to visit for a withdrawal that waits is then to be looked at afresh.
    pub(crate) passes_seen: u64,
    /// Prefixes changed, and so marked as changes, while the initial walk had
    /// yet to reach them. When it does, it does not send them again: one
    /// still pending moves to `walked`, so it goes before End-of-RIB; one
    /// already sent is skipped. Only during the initial walk; at most one
    /// entry per prefix of its range.
    pub(crate) changed_ahead: ironbgp_rib::growing::GrowingMap<Nlri<A>, ()>,
    pub(crate) end_of_rib: EndOfRib,
    /// End-of-RIB must wait for the controller's `CompleteReplay` (ADR-062).
    /// A copy of the daemon's [`StartupGate`](super::startup_gate::StartupGate)
    /// for this session, written only by `DaemonState::start_peer_queue` and
    /// `DaemonState::release_end_of_rib`.
    pub(crate) awaiting_replay: bool,
    /// Set when `CompleteReplay` releases End-of-RIB on this session; see
    /// [`ReplayBarrier`].
    pub(crate) replay_barrier: Option<ReplayBarrier>,
    /// The most prefixes a full UPDATE (one the next prefix would not have
    /// fitted) carried in the last pump that sent one, or, if a pump of
    /// walked prefixes sent none full, the average it sent: what the next
    /// window is sized and rounded by (the pump's flush rule). 0 until the
    /// first pump guesses it from the message size. A guess, for performance
    /// only: a window that is too large leaves an open UPDATE to hold back,
    /// one too small sends fewer prefixes per hold.
    pub(crate) prefixes_per_update: usize,
    /// The same guess for later changes. Lowered by a pump that built more of
    /// them than it could send, doubled by one that sent all it built with more
    /// waiting. While it was the walk's, changes that each had their own
    /// attributes were built by the hundred for each one sent (#286).
    pub(crate) changes_per_update: usize,
    /// And for the withdrawals that wait and what they wait for, whose turns
    /// alternate with the later changes' and may pack quite differently.
    pub(crate) waiting_per_update: usize,
    /// And for each of the two kinds of urgent work.
    pub(crate) urgent_per_update: usize,
    pub(crate) urgent_waiting_per_update: usize,
    /// An UPDATE other than End-of-RIB went while End-of-RIB was ready
    /// (tests' oracle for RFC 4724 §4's "once it completes").
    #[cfg(test)]
    pub(crate) end_of_rib_overtaken: bool,
}

impl<A: IpAddress> Default for FamilyQueue<A> {
    fn default() -> Self {
        Self {
            walked: DirtySet::default(),
            changes: DirtySet::default(),
            walk: None,
            follow_up: None,
            follow_up_since: 0,
            clock: 0,
            end_of_rib_at: 0,
            policy_at: 0,
            unsent: Unsent::default(),
            waiting: Waiting::default(),
            urgent_waiting: Waiting::default(),
            next_urgent: 0,
            urgent_held: ironbgp_rib::growing::GrowingMap::new(),
            recent: 0..0,
            recent_withdrawn: 0..0,
            recent_run: 0,
            passes_seen: 0,
            changed_ahead: ironbgp_rib::growing::GrowingMap::new(),
            end_of_rib: EndOfRib::NotDue,
            awaiting_replay: false,
            replay_barrier: None,
            prefixes_per_update: 0,
            changes_per_update: 0,
            waiting_per_update: 0,
            urgent_per_update: 0,
            urgent_waiting_per_update: 0,
            #[cfg(test)]
            end_of_rib_overtaken: false,
        }
    }
}

impl<A: IpAddress> FamilyQueue<A> {
    /// How many prefixes of `work` an UPDATE is guessed to carry.
    pub(crate) fn per_update(&mut self, work: Work) -> &mut usize {
        match work {
            Work::Walk => &mut self.prefixes_per_update,
            Work::Later => &mut self.changes_per_update,
            Work::Waiting => &mut self.waiting_per_update,
            Work::Urgent => &mut self.urgent_per_update,
            Work::UrgentWaiting => &mut self.urgent_waiting_per_update,
        }
    }

    /// Corrects the guess for `work` by a pump that sent `prefixes` in
    /// `updates` UPDATEs, `most_full` being the most in a full one (0: none
    /// was) and `left_unsent` whether it had built more than it sent.
    pub(crate) fn learn_packing(
        &mut self,
        work: Work,
        most_full: usize,
        prefixes: usize,
        updates: usize,
        left_unsent: bool,
    ) {
        #[cfg(test)]
        let left_unsent = (left_unsent
            || super::mutants::active(super::mutants::Mutant::ChangeEstimateFollowsAll))
            && !super::mutants::active(super::mutants::Mutant::ChangeEstimateKept);
        // Nothing sent, for want of room or time, says nothing.
        let Some(density) = prefixes.checked_div(updates) else {
            return;
        };
        let more = self.has(work);
        #[cfg(test)]
        let more =
            more && !super::mutants::active(super::mutants::Mutant::ChangeEstimateNeverRaised);
        let guess = self.per_update(work);
        if most_full > 0 {
            *guess = most_full;
        } else if work == Work::Walk || left_unsent {
            // No full UPDATE (every route its own attributes): what was sent
            // is the best guess there is.
            *guess = density.max(1);
        } else if more {
            // All that was built went, so the guess may be too low, never too
            // high. It rises while more waits, or a peer with room for one
            // UPDATE at a time would be sent as few in each for good. With
            // nothing left, a few changes went alone, and say nothing of how
            // many fit.
            *guess = guess.saturating_mul(2).min(HOLD_PREFIXES);
        }
    }

    /// Starts the initial walk over a table whose last prefix is `end`, if
    /// this session has had none. Only the first call per session counts:
    /// `false` for any other.
    pub(crate) fn start_initial_walk(&mut self, end: Option<Nlri<A>>) -> bool {
        if self.end_of_rib == EndOfRib::NotDue
            && self.walk.is_none_or(|w| w.mode != WalkMode::Initial)
        {
            // A pass already under way (none can be, before the initial
            // update, but if so) is redone after it.
            let now = self.tick();
            self.passes_seen += 1;
            if let Some(walk) = self.walk.take() {
                self.queue_follow_up(walk.mode, walk.since);
            }
            self.walk = Some(TableWalk::new(WalkMode::Initial, end, now));
            self.end_of_rib_at = now;
            return true;
        }
        false
    }

    /// Asks for a pass over the whole table: at once if none is under way,
    /// else as a follow-up once it ends (RFC 2918 §4: a refresh during a pass
    /// re-sends what that pass has already sent too, so it cannot just join
    /// it at its cursor).
    /// `end` is the last prefix of the table now.
    pub(crate) fn request_walk(&mut self, mode: WalkMode, end: Option<Nlri<A>>) {
        debug_assert_ne!(mode, WalkMode::Initial, "use start_initial_walk");
        let now = self.tick();
        self.passes_seen += 1;
        if mode == WalkMode::Reevaluate {
            self.policy_at = now;
        }
        match self.walk.as_mut() {
            None => self.walk = Some(TableWalk::new(mode, end, now)),
            #[cfg(test)]
            // The defect: the rest of the current pass answers the refresh.
            Some(walk)
                if mode == WalkMode::Refresh
                    && super::mutants::active(super::mutants::Mutant::RefreshJoinsTheWalk) =>
            {
                if walk.mode == WalkMode::Reevaluate {
                    walk.mode = WalkMode::Refresh;
                }
            }
            Some(_) => self.queue_follow_up(mode, now),
        }
    }

    fn queue_follow_up(&mut self, mode: WalkMode, since: u64) {
        let mode = mode.max(WalkMode::Reevaluate);
        // One pass serves every request, so it is as old as the first.
        if self.follow_up.is_none() {
            self.follow_up_since = since;
        }
        self.follow_up = Some(self.follow_up.map_or(mode, |f| f.max(mode)));
    }

    /// Marks `nlri`, changed outside a walk, as owed, unless a walk already
    /// has it pending. A change ahead of the initial walk's cursor is marked
    /// too, so that it does not wait for the walk (a route made during a
    /// dump), and recorded in `changed_ahead`, so that the walk does not
    /// send it a second time.
    pub(crate) fn mark_change(&mut self, nlri: Nlri<A>) {
        let nlri = nlri.masked();
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::UrgentDemotedByOrdinary) {
            self.walked.demote(&nlri);
            self.changes.demote(&nlri);
        }
        if self.walked.contains(&nlri) {
            return;
        }
        // Whether the peer held the prefix is not known from a change, so
        // `true` (see `Entry::was_advertised`); except ahead of the initial
        // walk, where it holds only what an earlier change sent.
        let mut was_advertised = true;
        if let Some(walk) = self.walk.filter(|w| w.mode == WalkMode::Initial) {
            if walk.is_ahead(nlri) {
                #[cfg(test)]
                if super::mutants::active(super::mutants::Mutant::ChangesAheadWaitForTheWalk) {
                    return;
                }
                was_advertised = self.changed_ahead.insert(nlri, ()).is_some();
            } else {
                #[cfg(test)]
                // The defect: a change the walk has passed is left to it.
                if walk.covers(nlri)
                    && super::mutants::active(super::mutants::Mutant::NothingBehindTheCursor)
                {
                    return;
                }
            }
        }
        self.changes.mark(nlri, was_advertised);
    }

    /// Puts `nlri`, if it is pending as a later change, ahead of the other
    /// later changes ([`DirtySet::put_ahead`]): a single change made through
    /// the management API, which should not wait behind a batch's backlog
    /// (ADR-082). One a walk has pending stays there: walked prefixes are
    /// served in their own turns. `held` says whether MRAI holds the change back.
    pub(crate) fn put_change_ahead(&mut self, nlri: Nlri<A>, held: bool) {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::SingleChangesNotAhead) {
            return;
        }
        let nlri = nlri.masked();
        if held && self.urgent_held.get(&nlri).is_none() {
            self.urgent_held.insert(nlri, false);
        }
        self.changes.put_ahead(&nlri);
        self.hurry(nlri);
    }

    /// The last change to `nlri` was asked for as urgent: it goes in the
    /// urgent changes' turns. `held` says whether MRAI holds that change back.
    ///
    /// The class belongs to what is owed, not to one version of it: the prefix
    /// stays urgent until its UPDATE has gone or nothing is owed, whatever
    /// changes it meanwhile, and while MRAI holds a change to it back. It
    /// lasts no longer than the session: what the next one is sent early is
    /// decided by [`recent_urgent`](super::recent_urgent). Nor does a prefix
    /// that nothing is owed for now become urgent later.
    pub(crate) fn make_urgent(&mut self, nlri: Nlri<A>, held: bool) {
        let nlri = nlri.masked();
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::UrgentIsOrdinary) {
            return;
        }
        if held {
            self.urgent_held.insert(nlri, true);
        }
        let ticket = self.next_urgent;
        self.next_urgent += 1;
        self.put_urgent(nlri, ticket);
        self.hurry(nlri);
    }

    /// Stops timing `nlri` if the peer is owed nothing for it: a change took it
    /// back to what the peer holds. It can stay pending until there is room.
    pub(crate) fn unhurry_if_settled(&mut self, adj: &AdjRibOut<A>, nlri: &Nlri<A>) {
        if self.hurried_since().is_none() {
            return;
        }
        let nlri = nlri.masked();
        if adj.owes(&nlri) == Owes::Nothing {
            self.walked.unhurry(&nlri);
            self.changes.unhurry(&nlri);
        }
    }

    /// Times `nlri` from now, wherever it is pending, if it is not timed yet.
    fn hurry(&mut self, nlri: Nlri<A>) {
        let now = Instant::now();
        self.walked.hurry(&nlri, now);
        self.changes.hurry(&nlri, now);
    }

    /// Since when the oldest single or urgent change has been pending, whether
    /// or not it waits for another route (ADR-101). Not one that MRAI holds
    /// back, nor a prefix that a new session is only sent early
    /// ([`make_recent_urgent`](Self::make_recent_urgent)).
    pub(crate) fn hurried_since(&self) -> Option<Instant> {
        let (walked, changes) = (self.walked.hurried_since(), self.changes.hurried_since());
        walked.into_iter().chain(changes).min()
    }

    /// `nlri`, which a new session is sent early because it was last originated
    /// as urgent, takes its place among the urgent changes: behind those made
    /// urgent in this session, now or later, but for a turn of its own
    /// ([`recent_run`](Self::recent_run)).
    pub(crate) fn make_recent_urgent(&mut self, nlri: Nlri<A>) {
        #[cfg(test)]
        let first = if super::mutants::active(super::mutants::Mutant::RecentBeforeNew) {
            0
        } else {
            RECENT
        };
        #[cfg(not(test))]
        let first = RECENT;
        let ticket = first + self.next_urgent;
        self.next_urgent += 1;
        self.put_urgent(nlri.masked(), ticket);
    }

    fn put_urgent(&mut self, nlri: Nlri<A>, ticket: u64) {
        self.walked.make_urgent(&nlri, ticket);
        self.changes.make_urgent(&nlri, ticket);
        if self.waiting.contains(&nlri) {
            self.waiting.remove(&nlri);
            self.urgent_waiting.push(nlri);
        }
    }

    /// The change to `nlri` that MRAI held back, if one was, has been released
    /// or replaced, and is pending now: urgent if it was held as urgent, and
    /// timed in any case.
    pub(crate) fn released(&mut self, nlri: Nlri<A>) {
        if self.urgent_held.is_empty() || urgent_forgotten() {
            return;
        }
        match self.urgent_held.remove(&nlri.masked()) {
            Some(true) => self.make_urgent(nlri, false),
            Some(false) => self.hurry(nlri.masked()),
            None => {}
        }
    }

    /// The change to `nlri` that MRAI held back, if one was, came to nothing:
    /// the peer has the route already.
    pub(crate) fn hold_came_to_nothing(&mut self, nlri: Nlri<A>) {
        self.urgent_held.remove(&nlri.masked());
    }

    /// Whether at least `n` of the prefixes sent early are pending and do not
    /// wait (ADR-101). Looks at `n` at the most.
    pub(crate) fn recent_offers(&self, n: usize) -> bool {
        let walked = self.walked.urgent.range(RECENT_TICKETS);
        let changes = self.changes.urgent.range(RECENT_TICKETS);
        walked.chain(changes).take(n).count() >= n
    }

    /// Whether MRAI may hold a single or urgent change back.
    pub(crate) fn holds_hurried(&self) -> bool {
        !self.urgent_held.is_empty()
    }

    /// The initial walk has reached `nlri`, which was changed while it was
    /// ahead (see `changed_ahead`): whether the change has dealt with it.
    /// If its UPDATE is still pending it moves to `walked`, to go before
    /// End-of-RIB; if it has gone, there is nothing more to send.
    pub(crate) fn reach_changed_ahead(&mut self, nlri: Nlri<A>) -> bool {
        let nlri = nlri.masked();
        if self.changed_ahead.remove(&nlri).is_none() {
            return false;
        }
        self.move_to_walked(nlri);
        true
    }

    /// Moves `nlri`, if it is pending as a change, to `walked`.
    fn move_to_walked(&mut self, nlri: Nlri<A>) {
        let since = self
            .changes
            .seq_of(&nlri)
            .and_then(|seq| self.changes.hurried.since.get(&seq).copied());
        if let Some(entry) = self.changes.remove(&nlri) {
            self.walked.mark(nlri, entry.was_advertised);
            self.walked.set_time(&nlri, entry.time);
            if let Some(since) = since {
                self.walked.hurry(&nlri, since);
            }
            #[cfg(test)]
            let entry = Entry {
                urgent: entry.urgent
                    && !super::mutants::active(super::mutants::Mutant::UrgentLostToTheWalk),
                ..entry
            };
            if entry.urgent {
                self.walked.make_urgent(&nlri, entry.ticket);
            }
            if entry.is_waiting() {
                self.walked.set_aside(&nlri);
            }
        }
    }

    /// Marks `nlri`, visited by the walk, as owed; `held` says whether the
    /// peer held it before the visit. A prefix already pending as a change
    /// stays there: one UPDATE, built when it goes, serves both. Except one
    /// changed after `CompleteReplay` that a pass asked for before it reaches:
    /// the pass owes it before End-of-RIB, so it moves to `walked`
    /// ([`ReplayBarrier`]).
    pub(crate) fn mark_walked(&mut self, nlri: Nlri<A>, held: bool) {
        let nlri = nlri.masked();
        if let Some(barrier) = self.replay_barrier
            && barrier.walks > 0
            && self
                .changes
                .seq_of(&nlri)
                .is_some_and(|seq| seq >= barrier.changes)
        {
            self.move_to_walked(nlri);
            return;
        }
        if !self.changes.contains(&nlri) {
            self.walked.mark(nlri, held);
        }
    }

    /// The walk has visited every prefix of its range: End-of-RIB is owed
    /// after what it marked if it was the initial walk, and the follow-up, if
    /// any, starts, over a table whose last prefix is now `end`.
    pub(crate) fn finish_walk(&mut self, end: Option<Nlri<A>>) {
        let ended = self.walk.take();
        if let Some(walk) = ended
            && walk.mode == WalkMode::Initial
            && self.end_of_rib == EndOfRib::NotDue
        {
            // The walk has been everywhere.
            self.recent = 0..0;
            #[cfg(test)]
            if super::mutants::active(super::mutants::Mutant::WithdrawnDroppedWithTheWalk) {
                self.recent_withdrawn = 0..0;
            }
            // Withdrawn from the Loc-RIB before the walk reached them.
            self.changed_ahead.clear();
            self.end_of_rib = EndOfRib::Due {
                after: self.walked.next_seq(),
            };
        }
        if ended.is_some()
            && let Some(barrier) = self.replay_barrier.as_mut()
            && barrier.walks > 0
        {
            barrier.walks -= 1;
            barrier.walked = self.walked.next_seq();
        }
        self.passes_seen += 1;
        self.walk = self
            .follow_up
            .take()
            .map(|mode| TableWalk::new(mode, end, self.follow_up_since));
    }

    /// Whether End-of-RIB may go now: it is owed, nothing the initial walk
    /// marked is still pending, and the replay is not awaited.
    pub(crate) fn end_of_rib_ready(&mut self) -> bool {
        // Drop the batch times before the oldest pending prefix of each set.
        self.walked.oldest_seq();
        self.changes.oldest_seq();
        self.end_of_rib_status() == EndOfRibStatus::Ready
    }

    /// Where End-of-RIB is, and what holds it back. The one decision of when
    /// it may go: [`end_of_rib_ready`](Self::end_of_rib_ready) is this
    /// being [`EndOfRibStatus::Ready`], and the export readback reports it.
    pub(crate) fn end_of_rib_status(&self) -> EndOfRibStatus {
        match self.end_of_rib {
            EndOfRib::Sent => EndOfRibStatus::Sent,
            EndOfRib::NotDue => EndOfRibStatus::NotDue,
            EndOfRib::Due { .. } if self.awaiting_replay => EndOfRibStatus::AwaitingReplay,
            EndOfRib::Due { .. } if self.owes_before_replay_barrier() && !barrier_ignored() => {
                EndOfRibStatus::ReplayBarrier
            }
            EndOfRib::Due { after } => {
                if self.walked.peek_oldest_seq().is_none_or(|seq| seq >= after)
                    && !self.end_of_rib_waits()
                {
                    EndOfRibStatus::Ready
                } else {
                    EndOfRibStatus::InitialUpdate
                }
            }
        }
    }

    /// `nlri`'s entry in `walked` or `changes`, if it is pending in either:
    /// the pump will build its UPDATE from the Adj-RIB-Out when it sends.
    pub(crate) fn pending_entry(&self, nlri: &Nlri<A>) -> Option<(Work, Entry)> {
        let nlri = nlri.masked();
        self.walked
            .entry(&nlri)
            .map(|e| (Work::Walk, e))
            .or_else(|| self.changes.entry(&nlri).map(|e| (Work::Later, e)))
    }

    /// Every pass that will visit `nlri`, in the order they will: the walk
    /// under way, if it has yet to reach it, then a queued follow-up over
    /// the whole table. Whether a visit owes the peer anything is the walk's
    /// rule (`walk::visit_owes`), applied by the reader to each: one that
    /// owes nothing does not excuse the next.
    pub(crate) fn revisits(&self, nlri: &Nlri<A>) -> impl Iterator<Item = Revisit> {
        let nlri = nlri.masked();
        let walk = self.walk.filter(|walk| {
            walk.is_ahead(nlri)
                // A change ahead of the initial walk has sent it, or is
                // pending: the walk skips it (`reach_changed_ahead`).
                && !(walk.mode == WalkMode::Initial && self.changed_ahead.contains_key(&nlri))
        });
        walk.map(|walk| Revisit::Walk(walk.mode))
            .into_iter()
            .chain(self.follow_up.map(Revisit::FollowUp))
    }

    /// `CompleteReplay`: End-of-RIB no longer awaits the replay, but goes only
    /// after every change marked until now (see the module documentation).
    pub(crate) fn release_end_of_rib(&mut self) {
        if self.awaiting_replay {
            self.replay_barrier = Some(ReplayBarrier {
                walks: u8::from(self.walk.is_some()) + u8::from(self.follow_up.is_some()),
                walked: self.walked.next_seq(),
                changes: self.changes.next_seq(),
            });
            let now = self.tick();
            if !barrier_ignored() && !fault(Fault::EndOfRibTimeNotMoved) {
                self.end_of_rib_at = now;
            }
        }
        self.awaiting_replay = false;
    }

    /// Whether anything [`ReplayBarrier`] covers is still owed: a pass asked
    /// for before `CompleteReplay`, or a prefix marked before the barrier in
    /// `walked` or `changes`. The one check of the barrier: End-of-RIB waits
    /// while this is `true`.
    fn owes_before_replay_barrier(&self) -> bool {
        let Some(barrier) = self.replay_barrier else {
            return false;
        };
        let ReplayBarrier {
            walks,
            walked,
            changes,
        } = barrier;
        walks > 0
            || self
                .walked
                .peek_oldest_seq()
                .is_some_and(|seq| seq < walked)
            || self
                .changes
                .peek_oldest_seq()
                .is_some_and(|seq| seq < changes)
    }

    /// While End-of-RIB is owed, the `seq` before which walked prefixes go
    /// ahead of it: what the initial walk marked, and what the passes asked
    /// for before `CompleteReplay` mark (all of `walked`, while they run).
    /// All of `walked` too while a pass is part of the initial update
    /// ([`initial_pass`](Self::initial_pass)).
    fn end_of_rib_horizon(&self, after: u64) -> Option<u64> {
        if self.initial_pass() && !fault(Fault::NeededHeldByEndOfRib) {
            return None;
        }
        match self.replay_barrier {
            Some(barrier) if barrier.walks > 0 => None,
            Some(barrier) => Some(after.max(barrier.walked)),
            None => Some(after),
        }
    }

    /// Up to `n` pending prefixes of `work`, oldest first. They stay pending.
    ///
    /// While End-of-RIB is owed, only what the initial walk marked, and what
    /// any walk marked before `CompleteReplay` ([`ReplayBarrier`]): a later
    /// pass's prefixes wait for it, so none can share an UPDATE with the
    /// last of the initial update and go out ahead of End-of-RIB.
    /// Not while End-of-RIB awaits the replay, which may be for good: then
    /// the initial update is not over, and they go as they come.
    #[cfg(test)]
    pub(crate) fn window(&mut self, work: Work, n: usize) -> Vec<(Nlri<A>, Entry)> {
        self.pending_of(work).take(n).collect()
    }

    /// The pending prefixes of `work` that can be sent now, oldest first, as an
    /// iterator.
    pub(crate) fn pending_of(&mut self, work: Work) -> impl Iterator<Item = (Nlri<A>, Entry)> + '_ {
        let (set, horizon, _) = self.source(work);
        set.offered_before(horizon)
    }

    /// The set that the prefixes of `work` are read from, oldest first, and the
    /// `seq` before which they may be sent now (see
    /// [`can_send`](Self::can_send)); and the index, which its reader asks
    /// about each withdrawal meanwhile.
    pub(crate) fn source(&mut self, work: Work) -> (&DirtySet<A>, Option<u64>, UnsentView<'_, A>) {
        let horizon = if work == Work::Walk {
            self.walked_horizon()
        } else {
            None
        };
        let set = if work == Work::Walk {
            self.walked.trim_front();
            &self.walked
        } else {
            self.changes.trim_front();
            &self.changes
        };
        let view = UnsentView {
            walked: &self.walked,
            unsent: &mut self.unsent,
        };
        (set, horizon, view)
    }

    /// The `seq` before which walked prefixes may be sent now, urgent or not:
    /// while End-of-RIB is owed, and does not await the replay, those of the
    /// initial update.
    fn walked_horizon(&self) -> Option<u64> {
        match self.end_of_rib {
            EndOfRib::Due { after } if !self.awaiting_replay => self.end_of_rib_horizon(after),
            _ => None,
        }
    }

    /// The urgent prefixes that can be sent now: those made urgent in this
    /// session, then those sent early because they were before it; or the other
    /// way round if it is their turn ([`recent_run`](Self::recent_run)).
    pub(crate) fn urgent_now(&self) -> impl Iterator<Item = Nlri<A>> + '_ {
        #[cfg(test)]
        let starved = super::mutants::active(super::mutants::Mutant::RecentStarved);
        #[cfg(not(test))]
        let starved = false;
        let (first, then) = if self.recent_run >= URGENT_RUN && !starved {
            (RECENT_TICKETS, NEW_TICKETS)
        } else {
            (NEW_TICKETS, RECENT_TICKETS)
        };
        self.urgent_in(first).chain(self.urgent_in(then))
    }

    /// Whether prefixes of both kinds ([`urgent_now`](Self::urgent_now)) are
    /// pending: they then take turns, an UPDATE at a time.
    pub(crate) fn recent_takes_turns(&self) -> bool {
        let any = |tickets: std::ops::Range<u64>| {
            [&self.walked, &self.changes]
                .iter()
                .any(|set| set.urgent.range(tickets.clone()).next().is_some())
        };
        any(NEW_TICKETS) && any(RECENT_TICKETS)
    }

    /// An UPDATE of urgent prefixes with `carried` is about to be taken out:
    /// counts it for [`recent_run`](Self::recent_run).
    pub(crate) fn urgent_sent(&mut self, carried: &[Nlri<A>]) {
        if !self.recent_takes_turns() {
            self.recent_run = 0;
            return;
        }
        let recent = carried.iter().any(|nlri| {
            self.pending_entry(nlri)
                .is_some_and(|(_, entry)| entry.urgent && entry.ticket >= RECENT)
        });
        self.recent_run = if recent { 0 } else { self.recent_run + 1 };
    }

    /// The urgent prefixes with a ticket in `tickets` that can be sent now, in
    /// that order, whichever set they are in.
    fn urgent_in(&self, tickets: std::ops::Range<u64>) -> impl Iterator<Item = Nlri<A>> + '_ {
        let horizon = self.walked_horizon();
        let mut walked = self
            .walked
            .urgent_before(tickets.clone(), horizon)
            .peekable();
        let mut changes = self.changes.urgent_before(tickets, None).peekable();
        std::iter::from_fn(move || {
            let from_walked = match (walked.peek(), changes.peek()) {
                (Some((_, w)), Some((_, c))) => w.ticket < c.ticket,
                (w, _) => w.is_some(),
            };
            let next = if from_walked {
                walked.next()
            } else {
                changes.next()
            };
            next.map(|(nlri, _)| nlri)
        })
    }

    /// Whether [`source`](Self::source) would offer anything of `work` now:
    /// [`has`](Self::has), less walked prefixes that must wait for
    /// End-of-RIB. What the pump chooses to send by, so that it never
    /// chooses work it cannot send.
    pub(crate) fn can_send(&mut self, work: Work) -> bool {
        match (work, self.end_of_rib) {
            (Work::Walk, EndOfRib::Due { after }) if !self.awaiting_replay => {
                // Walked prefixes first: what End-of-RIB needs is asked of
                // the index, which takes in what the walk noted (`Unsent`).
                let horizon = self.end_of_rib_horizon(after);
                self.walked.pending_before(horizon).next().is_some()
                    || self.end_of_rib_needs().next().is_some()
            }
            (Work::Urgent, _) => self.urgent_now().next().is_some(),
            _ => self.has(work),
        }
    }

    /// Whether what the walk marks next can join a window of walked prefixes:
    /// a walk is under way, and End-of-RIB holds none of `walked` back
    /// ([`source`](Self::source)'s horizon). The pump's flush rule holds an
    /// open UPDATE of walked prefixes back only then: otherwise nothing more
    /// can join it, and it goes (`pump.rs`).
    pub(crate) fn walk_feeds_window(&self) -> bool {
        self.walk.is_some()
            && match self.end_of_rib {
                EndOfRib::Due { after } if !self.awaiting_replay => {
                    self.end_of_rib_horizon(after).is_none()
                }
                _ => true,
            }
    }

    /// Takes `nlri` out of whichever set has it: nothing is owed for it any more,
    /// though no UPDATE went.
    pub(crate) fn settle(&mut self, nlri: &Nlri<A>) {
        self.waiting.remove(nlri);
        self.urgent_waiting.remove(nlri);
        self.walked.settle(nlri);
        self.changes.settle(nlri);
    }

    /// Takes `nlri` out of whichever set has it: its UPDATE was accepted, or
    /// none is owed.
    pub(crate) fn remove(&mut self, nlri: &Nlri<A>) {
        self.waiting.remove(nlri);
        self.urgent_waiting.remove(nlri);
        if self.walked.remove(nlri).is_some() {
            self.unsent.left(&self.walked);
        } else {
            self.changes.remove(nlri);
        }
    }

    /// Whether any prefix of `work` is pending. A withdrawal that waits counts
    /// as [`Work::Waiting`] or [`Work::UrgentWaiting`] only, and an urgent
    /// prefix as one of the urgent kinds only.
    pub(crate) fn has(&self, work: Work) -> bool {
        match work {
            Work::Walk => self.walked.offered() > 0,
            Work::Later => self.changes.offered() > 0,
            Work::Waiting => !self.waiting.is_empty(),
            Work::Urgent => !self.walked.urgent.is_empty() || !self.changes.urgent.is_empty(),
            Work::UrgentWaiting => !self.urgent_waiting.is_empty(),
        }
    }

    /// Prefixes pending, of either kind.
    pub(crate) fn pending(&self) -> usize {
        self.walked.len() + self.changes.len()
    }

    fn withdrawn_to_visit(&self) -> bool {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::WithdrawnNotWork) {
            return false;
        }
        !self.recent_withdrawn.is_empty()
    }

    /// Whether anything can be sent: a prefix, a walk, what was last withdrawn
    /// as urgent, or an End-of-RIB that does not await the replay.
    pub(crate) fn has_work(&self) -> bool {
        self.pending() > 0
            || self.walk.is_some()
            || self.withdrawn_to_visit()
            || (matches!(self.end_of_rib, EndOfRib::Due { .. }) && !self.awaiting_replay)
    }

    /// Whether `nlri` is pending, or ahead of the walk (owed if the walk finds
    /// it in the table).
    #[cfg(test)]
    pub(crate) fn owes(&self, nlri: &Nlri<A>) -> bool {
        self.walked.contains(nlri)
            || self.changes.contains(nlri)
            || self.walk.is_some_and(|w| w.is_ahead(*nlri))
    }
}

/// While both are pending, how many UPDATEs of a walk's prefixes a session is
/// sent for each UPDATE of later changes. See [`PeerQueue::walk_run`].
pub(crate) const WALK_RUN: usize = 3;

/// While urgent changes and anything else are both pending, how many UPDATEs
/// of urgent changes a session is sent for each UPDATE of all the rest. See
/// [`PeerQueue::urgent_run`].
pub(crate) const URGENT_RUN: usize = 3;

/// `Mutant::UrgentForgottenAtMrai` (test builds only): an urgent change that
/// MRAI held back is released as an ordinary one.
fn urgent_forgotten() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::UrgentForgottenAtMrai);
    #[cfg(not(test))]
    false
}

/// See [`PeerQueue::take_spare`].
pub(crate) type Spare = (Option<UnsentIndex<Ipv4Addr>>, Option<UnsentIndex<Ipv6Addr>>);

/// What one Established session still owes its peer. See the module
/// documentation.
#[derive(Debug)]
// Each flag is independent of the others.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct PeerQueue {
    /// Which session this is: a number no earlier session of any peer had.
    pub(crate) generation: u64,
    /// When the session was Established, for the time to each End-of-RIB.
    pub(crate) established_at: Instant,
    pub(crate) v4: FamilyQueue<Ipv4Addr>,
    pub(crate) v6: FamilyQueue<Ipv6Addr>,
    /// A wait for room in the session's queue, or for the next turn after a
    /// hold's budget ran out, is registered with the event loop and has not
    /// fired yet.
    pub(crate) waiting: bool,
    /// How fast the session may be sent bulk (`send_rate_limit`, ADR-123);
    /// `None` is no limit.
    pub(crate) limit: Option<SendLimit>,
    /// A wait for the limit is registered with the event loop and has not fired
    /// yet. Apart from `waiting`: an urgent change that waits for room must not
    /// wait for the limit as well.
    pub(crate) paced: bool,
    /// Since when bulk is held back by the limit, less what was counted.
    held_since: Option<Instant>,
    /// The part of a millisecond of that not yet counted.
    held_rest: Duration,
    /// Per [`Work`] kind, whether its next turn serves IPv6 first: the
    /// family that was not served last in a turn of that kind. See
    /// [`PeerQueue::next_first`].
    v6_first: [bool; Work::KINDS],
    /// Whether, while both are pending, the next UPDATE that is not the
    /// walks' is for a withdrawal that waits ([`Work::Waiting`]) and not of
    /// [`Work::Later`]: they alternate.
    pub(crate) waiting_next: bool,
    /// As `waiting_next`, between the two kinds of urgent work.
    pub(crate) urgent_waiting_next: bool,
    /// UPDATEs of urgent changes sent, across both families, since the last
    /// UPDATE of anything else, up to [`URGENT_RUN`]: then the rest, if any is
    /// pending, gets the next one. Kept from one hold and wake-up to the next,
    /// so that a peer with room for one UPDATE at a time is sent both kinds.
    pub(crate) urgent_run: usize,
    /// The rest was owed an UPDATE and could not send one (what a walk visited
    /// owed nothing, say): an urgent one goes before it is tried again, so
    /// that urgent changes never wait for more than one such attempt.
    pub(crate) rest_tried: bool,
    /// UPDATEs of walked prefixes sent, across both families, since the last
    /// UPDATE of later changes. While both are pending, later changes get the
    /// next UPDATE once this reaches [`WALK_RUN`]; while none are pending it
    /// stays there, so the first change after a quiet spell goes next.
    pub(crate) walk_run: usize,
    /// Whether a walk step gets the next hold that has one prefix left while
    /// something is pending to send. They take turns, sending first: if sending
    /// always got it, the walk and End-of-RIB would wait for as long as changes
    /// come, and if the walk did, the changes would wait for the walk.
    pub(crate) walk_has_last: bool,
    /// The session's queue was found closed: the session is over, and what it
    /// was owed has been dropped.
    pub(crate) closed: bool,
    /// The session's outbound gauges, set after every turn (`pump::publish`).
    pub(crate) gauges: crate::metrics::OutboundGauges,
}

impl PeerQueue {
    /// Since when the oldest single or urgent change of either family has been
    /// pending.
    pub(crate) fn hurried_since(&self) -> Option<Instant> {
        let (v4, v6) = (self.v4.hurried_since(), self.v6.hurried_since());
        v4.into_iter().chain(v6).min()
    }

    /// Whether the walk step about to be made gets the last prefix of its hold
    /// ([`walk_has_last`](Self::walk_has_last)), and passes the turn on.
    pub(crate) fn take_last(&mut self) -> bool {
        #[cfg(test)]
        {
            use super::mutants::{Mutant, active};
            if active(Mutant::LastNeverWalks) || active(Mutant::LastAlwaysWalks) {
                return active(Mutant::LastAlwaysWalks);
            }
        }
        let had = self.walk_has_last;
        self.walk_has_last = !had;
        had
    }

    pub(crate) fn new(generation: u64, established_at: Instant, peer: IpAddr) -> Self {
        Self {
            gauges: crate::metrics::OutboundGauges::new(peer),
            generation,
            established_at,
            v4: FamilyQueue::default(),
            v6: FamilyQueue::default(),
            waiting: false,
            limit: None,
            paced: false,
            held_since: None,
            held_rest: Duration::ZERO,
            v6_first: [false; Work::KINDS],
            waiting_next: false,
            urgent_waiting_next: false,
            urgent_run: 0,
            rest_tried: false,
            walk_run: WALK_RUN,
            walk_has_last: false,
            closed: false,
        }
    }

    /// Whether bulk (everything but urgent changes and End-of-RIB) may be sent
    /// now: always, without a limit.
    pub(crate) fn bulk_may_go(&mut self) -> bool {
        self.limit
            .as_mut()
            .is_none_or(|limit| limit.allows(hold_now()))
    }

    /// The whole milliseconds bulk was held back by the limit until `now` and
    /// that no earlier call gave, if any. It is held back from now on if `held`.
    pub(crate) fn held_back(&mut self, held: bool, now: Instant) -> Option<u64> {
        #[cfg(test)]
        let held = held
            || (self.held_since.is_some()
                && super::mutants::active(super::mutants::Mutant::IdleCountedAsHeld));
        if let Some(since) = self.held_since.take() {
            self.held_rest += now.saturating_duration_since(since);
        }
        self.held_since = held.then_some(now);
        let ms = u64::try_from(self.held_rest.as_millis()).unwrap_or(u64::MAX);
        self.held_rest = self.held_rest.saturating_sub(Duration::from_millis(ms));
        (ms > 0).then_some(ms)
    }

    /// Whether any urgent change can be sent now.
    pub(crate) fn urgent_can_go(&mut self) -> bool {
        [Work::Urgent, Work::UrgentWaiting]
            .iter()
            .any(|&work| self.v4.can_send(work) || self.v6.can_send(work))
    }

    /// Counts `prefixes` of `work`, just sent, against the limit.
    pub(crate) fn count_sent(&mut self, work: Work, prefixes: usize) {
        if let Some(limit) = &mut self.limit {
            match work {
                Work::Urgent | Work::UrgentWaiting => limit.passed(prefixes),
                Work::Walk | Work::Later | Work::Waiting => limit.sent(prefixes),
            }
        }
    }

    /// Whether a turn of `work` serves IPv6 first.
    pub(crate) fn v6_first(&self, work: Work) -> bool {
        self.v6_first[Self::rotation(work)]
    }

    /// Which of `v6_first` is `work`'s.
    fn rotation(work: Work) -> usize {
        #[cfg(test)]
        if work == Work::Waiting
            && super::mutants::active(super::mutants::Mutant::WaitingSharesRotation)
        {
            return Work::Later as usize;
        }
        #[cfg(test)]
        if work == Work::Urgent
            && super::mutants::active(super::mutants::Mutant::UrgentSharesRotation)
        {
            return Work::Later as usize;
        }
        work as usize
    }

    /// A turn of `work` ended; `last_v6` is the family it sent an UPDATE of
    /// last, if any. The next turn of that kind serves the other family
    /// first, so while both have work of that kind pending they take turns.
    /// Each kind keeps its own rotation: with one rotation for both, turns
    /// of the two kinds alternate it in step, and one family could be first
    /// in every turn of one kind, and so, with one UPDATE per later turn,
    /// take every later slot.
    pub(crate) fn next_first(&mut self, work: Work, last_v6: Option<bool>) {
        if let Some(last_v6) = last_v6 {
            self.v6_first[Self::rotation(work)] = !last_v6;
        }
    }

    pub(crate) fn has_work(&self) -> bool {
        !self.closed && (self.v4.has_work() || self.v6.has_work())
    }

    /// The session is over: nothing is owed any more, walks included. Returns
    /// what was, for the caller to drop off the lock: it can hold an entry for
    /// every prefix of the table.
    #[must_use]
    pub(crate) fn close(&mut self) -> (FamilyQueue<Ipv4Addr>, FamilyQueue<Ipv6Addr>) {
        self.closed = true;
        (std::mem::take(&mut self.v4), std::mem::take(&mut self.v6))
    }

    /// What the indexes of unsent announcements keep from a large load that has
    /// been sent, if they do, for the caller to drop off the lock.
    #[must_use]
    pub(crate) fn take_spare(&mut self) -> Option<Spare> {
        let spare = (self.v4.unsent.take_spare(), self.v6.unsent.take_spare());
        (spare.0.is_some() || spare.1.is_some()).then_some(spare)
    }

    /// What the pending sets of a burst that has been sent took, if anything
    /// is kept, for the caller to drop off the lock ([`DirtySet::release`]).
    #[must_use]
    pub(crate) fn take_pending_spare(&mut self) -> Option<PendingSpare> {
        let mut v4 = self.v4.walked.take_spare();
        v4.append(self.v4.changes.take_spare());
        let mut v6 = self.v6.walked.take_spare();
        v6.append(self.v6.changes.take_spare());
        (!v4.is_empty() || !v6.is_empty()).then_some((v4, v6))
    }

    /// What the waiting withdrawals of a burst that is over took, if anything
    /// is kept, for the caller to drop off the lock (ADR-101).
    #[must_use]
    pub(crate) fn take_waiting_spare(&mut self) -> Option<super::overlap::WaitingSpare> {
        let mut spare = (self.v4.waiting.take_spare(), self.v6.waiting.take_spare());
        spare.0.append(self.v4.urgent_waiting.take_spare());
        spare.1.append(self.v6.urgent_waiting.take_spare());
        (!spare.0.is_empty() || !spare.1.is_empty()).then_some(spare)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long, on the hold's clock, a hold of `limits` lasts when every
    /// unit of work takes `unit`: the clock is moved forward by `unit` per
    /// prefix spent until the budget says the hold is over.
    fn hold_length(limits: HoldLimits, unit: Duration) -> Duration {
        let start = hold_now();
        let mut budget = HoldBudget::new(limits);
        let mut units = 0;
        while !budget.spent() {
            assert!(units < 1_000_000, "the hold never ended");
            hold_trace::advance(unit);
            budget.spend(1);
            units += 1;
        }
        hold_now() - start
    }

    /// ADR-068: a reading of the clock ends the hold once the next stretch
    /// would pass its time, so with work of steady cost a hold ends within
    /// its time, not one stretch after it, and not more than two stretches
    /// before. 10 µs a unit, so 160 µs a stretch, against 1 ms, on a frozen
    /// clock: the time is only the work, so preemption cannot decide it.
    #[test]
    fn a_hold_of_steady_work_ends_within_its_time() {
        let _frozen = hold_trace::freeze();
        let limits = HoldLimits {
            prefixes: usize::MAX,
            time: Duration::from_millis(1),
        };
        let stretch = Duration::from_micros(10) * u32::try_from(TIME_CHECK).unwrap();
        let held = hold_length(limits, Duration::from_micros(10));
        assert!(held <= limits.time, "held {held:?}, over {:?}", limits.time);
        assert!(
            held + 2 * stretch > limits.time,
            "held {held:?}: ended early"
        );
    }

    /// Negative control: when a reading ends the hold only once its time is
    /// past, the hold ends a stretch after it, and the check fails.
    #[test]
    fn the_steady_work_check_fails_when_the_check_is_unpredicted() {
        let _on =
            super::super::mutants::activate(super::super::mutants::Mutant::HoldCheckUnpredicted);
        let failed = std::panic::catch_unwind(a_hold_of_steady_work_ends_within_its_time).is_err();
        assert!(
            failed,
            "the check passed with readings that predict nothing"
        );
    }

    fn p(i: u8) -> Nlri<Ipv4Addr> {
        Nlri::new(Ipv4Addr::new(10, i, 0, 0), 16).unwrap()
    }

    fn names<A: IpAddress>(window: Vec<(Nlri<A>, Entry)>) -> Vec<Nlri<A>> {
        window.into_iter().map(|(n, _)| n).collect()
    }

    /// ADR-126: only single and urgent changes are timed, each from when it was
    /// first asked for, until it has gone, wherever it is pending meanwhile.
    #[test]
    fn single_and_urgent_changes_are_timed_until_they_have_gone() {
        let mut q = FamilyQueue::default();
        for i in 1..=5 {
            q.changes.mark(p(i), true);
        }
        assert_eq!(q.hurried_since(), None, "bulk is not timed");
        q.make_recent_urgent(p(5));
        assert_eq!(
            q.hurried_since(),
            None,
            "nor what a new session is sent early"
        );

        let start = Instant::now();
        q.put_change_ahead(p(1), false);
        let first = q.hurried_since().expect("a single change is");
        assert!(first >= start);
        std::thread::sleep(Duration::from_millis(2));
        q.make_urgent(p(2), false);
        q.make_urgent(p(1), false);
        assert_eq!(
            q.hurried_since(),
            Some(first),
            "from when it was first asked for"
        );

        q.changes.set_aside(&p(1));
        assert_eq!(q.hurried_since(), Some(first), "waiting for another route");
        q.move_to_walked(p(1));
        assert_eq!(q.hurried_since(), Some(first), "taken over by the walk");
        q.walked.remove(&p(1));
        let second = q.hurried_since().expect("the other has not gone");
        assert!(second > first);
        q.changes.remove(&p(2));
        assert_eq!(q.hurried_since(), None);

        q.make_urgent(p(9), true);
        assert_eq!(q.hurried_since(), None, "held back by MRAI: not pending");
    }

    /// ADR-126: a single change is timed too where a walk has the prefix pending
    /// already, and from its release if MRAI held it back.
    #[test]
    fn a_single_change_is_timed_in_a_walk_and_after_mrai() {
        let mut q = FamilyQueue::default();
        q.walked.mark(p(1), true);
        q.put_change_ahead(p(1), false);
        assert!(q.hurried_since().is_some(), "pending in the walk");
        q.walked.remove(&p(1));

        q.put_change_ahead(p(2), true);
        assert_eq!(q.hurried_since(), None, "held back: not pending");
        q.changes.mark(p(2), true);
        q.released(p(2));
        assert!(q.hurried_since().is_some(), "released");
        assert!(q.changes.urgent.is_empty(), "and still not urgent");
        q.changes.remove(&p(2));

        q.put_change_ahead(p(3), true);
        q.hold_came_to_nothing(p(3));
        q.changes.mark(p(3), true);
        q.released(p(3));
        assert_eq!(
            q.hurried_since(),
            None,
            "a later change is not the single one"
        );

        // Held as urgent, a single change to it does not make it less.
        q.make_urgent(p(4), true);
        q.put_change_ahead(p(4), true);
        q.changes.mark(p(4), true);
        q.released(p(4));
        assert!(!q.changes.urgent.is_empty());
    }

    /// ADR-082: a prefix put ahead is offered before every prefix not put
    /// ahead, in the order the prefixes were put ahead, each once; its `seq`
    /// and `was_advertised` stay as they were, so the age of the set
    /// (`oldest_seq`, which the replay barrier reads) is unchanged.
    #[test]
    fn a_prefix_put_ahead_goes_first_and_keeps_its_place_in_age() {
        let mut set = DirtySet::default();
        for i in 1..=5 {
            set.mark(p(i), i % 2 == 0);
        }
        let seq4 = set.seq_of(&p(4));
        set.put_ahead(&p(4));
        set.put_ahead(&p(2));
        set.put_ahead(&p(4)); // again: no second place
        set.put_ahead(&p(9)); // not pending: nothing
        assert_eq!(
            names(set.window(10)),
            vec![p(4), p(2), p(1), p(3), p(5)],
            "ahead first, in the order put ahead; then the rest in mark order"
        );
        assert_eq!(set.len(), 5);
        assert_eq!(set.seq_of(&p(4)), seq4);
        assert_eq!(set.entry(&p(4)).map(|e| e.was_advertised), Some(true));
        assert_eq!(set.oldest_seq(), set.seq_of(&p(1)));
        // Marked again while ahead: it stays where it is.
        set.mark(p(2), false);
        assert_eq!(names(set.window(2)), vec![p(4), p(2)]);
    }

    /// A prefix put ahead and sent, then marked again, is an ordinary later
    /// change: it goes to the back. Sending the rest leaves nothing behind.
    #[test]
    fn a_prefix_put_ahead_and_sent_is_ordinary_when_marked_again() {
        let mut set = DirtySet::default();
        for i in 1..=3 {
            set.mark(p(i), true);
        }
        set.put_ahead(&p(3));
        assert_eq!(set.remove(&p(3)).map(|e| e.was_advertised), Some(true));
        assert_eq!(names(set.window(10)), vec![p(1), p(2)]);
        set.mark(p(3), false);
        assert_eq!(names(set.window(10)), vec![p(1), p(2), p(3)]);
        for i in 1..=3 {
            set.remove(&p(i));
        }
        assert!(set.is_empty());
        assert_eq!(set.window(10), vec![]);
        assert_eq!(set.oldest_seq(), None);
    }

    /// A horizon (`pending_before`) bounds what is put ahead too: nothing
    /// marked after it is offered, wherever it stands.
    #[test]
    fn a_horizon_holds_back_a_prefix_put_ahead_after_it() {
        let mut set = DirtySet::default();
        set.mark(p(1), true);
        let horizon = set.next_seq();
        set.mark(p(2), true);
        set.put_ahead(&p(2));
        assert_eq!(names(set.window_before(10, Some(horizon))), vec![p(1)]);
        assert_eq!(names(set.window(10)), vec![p(2), p(1)]);
    }

    /// Many puts ahead of prefixes then sent leave one record in the lists
    /// for each prefix offered, none stale.
    #[test]
    fn the_ahead_lane_stays_bounded_by_what_is_pending() {
        let mut set = DirtySet::default();
        set.mark(p(0), true);
        for round in 0..10_000_u32 {
            let n = p(u8::try_from(round % 200).unwrap() + 1);
            set.mark(n, true);
            set.put_ahead(&n);
            set.remove(&n);
        }
        assert!(set.ahead.is_empty(), "{}", set.ahead.len());
        assert_eq!(set.order_len(), set.offered());
        assert_eq!(names(set.window(10)), vec![p(0)]);
    }

    /// #700: a prefix is offered at most once in a pass over the set, also
    /// after it waited (ADR-101) and was offered again. In the lane before
    /// #286, `set_aside` left the prefix's item there, stale, and
    /// `offer_again` added a second one with the same `seq`, which made the
    /// first live again: the window held the prefix twice, and the pump packed
    /// it twice into one UPDATE. The lane now takes the item out in
    /// `set_aside`. Both ways in: put ahead (ADR-082) and then waited, and
    /// offered again twice. The set is the same for both families; both are
    /// checked.
    #[test]
    fn a_prefix_that_waited_is_offered_once() {
        offered_once(p);
        offered_once(|i| {
            Nlri::new(
                std::net::Ipv6Addr::new(0x2001, 0xdb8, u16::from(i), 0, 0, 0, 0, 0),
                48,
            )
            .unwrap()
        });
    }

    fn offered_once<A: IpAddress>(p: impl Fn(u8) -> Nlri<A>) {
        // Put ahead by a single change, then a withdrawal that waits, then
        // not owed any more.
        let mut set = DirtySet::default();
        for i in 1..=3 {
            set.mark(p(i), true);
        }
        set.put_ahead(&p(2));
        set.set_aside(&p(2));
        // No window between (each trims the lane's stale front items, which
        // would hide the defect).
        assert_eq!(set.offered(), 2);
        set.offer_again(&p(2));
        assert_eq!(names(set.window(10)), vec![p(2), p(1), p(3)]);
        assert_eq!(set.offered(), 3);
        // Waited, offered again, waited and offered again.
        let mut set = DirtySet::default();
        for i in 1..=3 {
            set.mark(p(i), true);
        }
        for _ in 0..3 {
            set.set_aside(&p(3));
            set.offer_again(&p(3));
        }
        assert_eq!(names(set.window(10)), vec![p(3), p(1), p(2)]);
        assert_eq!(set.offered(), 3);
        // The lane holds one item for it, and none once it is sent.
        assert_eq!(set.ahead.len(), 1, "{:?}", set.ahead);
        set.remove(&p(3));
        assert_eq!(names(set.window(10)), vec![p(1), p(2)]);
    }

    /// One operation on a [`DirtySet`], on prefix `.0` where there is one.
    #[derive(Clone, Debug)]
    enum SetOp {
        Mark(u8),
        PutAhead(u8),
        MakeUrgent(u8),
        SetAside(u8),
        OfferAgain(u8),
        Remove(u8),
        /// Reads a window, and checks it. Only here and at the end: each read
        /// trims the lane's stale front items, which may hide a defect.
        Window,
    }

    fn set_op() -> impl proptest::strategy::Strategy<Value = SetOp> {
        use proptest::prelude::*;
        prop_oneof![
            3 => (0..3u8).prop_map(SetOp::Mark),
            2 => (0..3u8).prop_map(SetOp::PutAhead),
            2 => (0..3u8).prop_map(SetOp::MakeUrgent),
            2 => (0..3u8).prop_map(SetOp::SetAside),
            2 => (0..3u8).prop_map(SetOp::OfferAgain),
            2 => (0..3u8).prop_map(SetOp::Remove),
            2 => Just(SetOp::Window),
        ]
    }

    /// The contract of a pass over the set (#700), against a plain model of
    /// which prefixes are pending and which wait: after any sequence of
    /// operations, a window offers each pending prefix that does not wait
    /// exactly once, those put ahead (or offered again) before the rest, and
    /// nothing else. `Err` names the first operation after which it did not.
    fn offers_each_once(ops: &[SetOp]) -> Result<(), String> {
        // Per prefix: (ahead, aside), the flags' meaning as documented on
        // `Entry`; it waits if aside and not ahead. Those made urgent, with
        // the number of the operation that made them so, are offered apart, in
        // that order, unless they wait.
        let mut model: std::collections::BTreeMap<u8, (bool, bool)> = Default::default();
        let mut urgent: std::collections::BTreeMap<u8, u64> = Default::default();
        let mut set = DirtySet::default();
        let check = |set: &mut DirtySet<Ipv4Addr>,
                     model: &std::collections::BTreeMap<u8, (bool, bool)>,
                     urgent: &std::collections::BTreeMap<u8, u64>,
                     after: &str| {
            let mut apart: Vec<(u64, Nlri<Ipv4Addr>)> = urgent
                .iter()
                .filter(|(i, _)| !model[i].1)
                .map(|(&i, &at)| (at, p(i)))
                .collect();
            apart.sort_unstable();
            let apart: Vec<_> = apart.into_iter().map(|(_, n)| n).collect();
            let offered_apart: Vec<_> = set
                .urgent_before(0..u64::MAX, None)
                .map(|(n, _)| n)
                .collect();
            if offered_apart != apart {
                return Err(format!(
                    "after {after}: urgent {offered_apart:?}, expected {apart:?}"
                ));
            }
            let offered = names(set.window_before(usize::MAX, None));
            let unique: BTreeSet<_> = offered.iter().copied().collect();
            let expected: BTreeSet<_> = model
                .iter()
                .filter(|(i, (ahead, aside))| (*ahead || !*aside) && !urgent.contains_key(i))
                .map(|(&i, _)| p(i))
                .collect();
            let ahead_first = offered
                .iter()
                .map(|n| model[&(n.prefix().ip().octets()[1])].0)
                .collect::<Vec<_>>()
                .windows(2)
                .all(|w| w[0] || !w[1]);
            if offered.len() == unique.len()
                && unique == expected
                && ahead_first
                && set.offered() == expected.len()
            {
                Ok(())
            } else {
                Err(format!(
                    "after {after}: offered {offered:?}, expected each of {expected:?} once"
                ))
            }
        };
        for (k, op) in ops.iter().enumerate() {
            match *op {
                SetOp::Mark(i) => {
                    set.mark(p(i), true);
                    model.entry(i).or_insert((false, false));
                }
                SetOp::PutAhead(i) => {
                    set.put_ahead(&p(i));
                    if let Some(e) = model.get_mut(&i).filter(|e| !e.0 && !e.1)
                        && !urgent.contains_key(&i)
                    {
                        e.0 = true;
                    }
                }
                SetOp::MakeUrgent(i) => {
                    set.make_urgent(&p(i), k as u64);
                    if let Some((ahead, aside)) = model.get_mut(&i)
                        && !urgent.contains_key(&i)
                    {
                        // Offered again after it waited: it waits no more.
                        *aside = *aside && !*ahead;
                        *ahead = false;
                        urgent.insert(i, k as u64);
                    }
                }
                SetOp::SetAside(i) => {
                    set.set_aside(&p(i));
                    if let Some(e) = model.get_mut(&i) {
                        *e = (false, true);
                    }
                }
                SetOp::OfferAgain(i) => {
                    set.offer_again(&p(i));
                    if let Some(e) = model.get_mut(&i).filter(|e| e.1 && !e.0) {
                        if urgent.contains_key(&i) {
                            e.1 = false;
                        } else {
                            e.0 = true;
                        }
                    }
                }
                SetOp::Remove(i) => {
                    set.remove(&p(i));
                    model.remove(&i);
                    urgent.remove(&i);
                }
                SetOp::Window => check(&mut set, &model, &urgent, &format!("{k} ({op:?})"))?,
            }
        }
        check(&mut set, &model, &urgent, "the end")
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

        #[test]
        fn a_window_offers_each_prefix_that_does_not_wait_once(
            ops in proptest::collection::vec(set_op(), 1..40)
        ) {
            if let Err(e) = offers_each_once(&ops) {
                proptest::prop_assert!(false, "{}", e);
            }
        }
    }

    /// Negative control: with a second lane item for a prefix that goes
    /// ahead again, as before #700, the property fails, at a fixed seed, in
    /// the cases the property test runs.
    #[test]
    fn the_offered_once_property_fails_with_two_lane_items() {
        let _on = super::super::mutants::activate(super::super::mutants::Mutant::LaneItemTwice);
        let mut runner = proptest::test_runner::TestRunner::new_with_rng(
            proptest::prelude::ProptestConfig {
                cases: 512,
                failure_persistence: None,
                ..proptest::prelude::ProptestConfig::default()
            },
            proptest::test_runner::TestRng::deterministic_rng(
                proptest::test_runner::RngAlgorithm::ChaCha,
            ),
        );
        let found = runner.run(&proptest::collection::vec(set_op(), 1..40), |ops| {
            offers_each_once(&ops).map_err(proptest::test_runner::TestCaseError::fail)
        });
        assert!(found.is_err(), "the property passed with two lane items");
    }

    /// Negative control: with a second lane item for a prefix that goes
    /// ahead again, as before #700, the check fails.
    #[test]
    fn the_offered_once_check_fails_with_two_lane_items() {
        let _on = super::super::mutants::activate(super::super::mutants::Mutant::LaneItemTwice);
        let failed = std::panic::catch_unwind(a_prefix_that_waited_is_offered_once).is_err();
        assert!(failed, "the check passed with two lane items");
    }

    #[test]
    fn a_prefix_marked_twice_keeps_its_place_and_first_flag() {
        let mut set = DirtySet::default();
        set.mark(p(1), false);
        set.mark(p(2), true);
        set.mark(p(1), true);
        let window: Vec<_> = set
            .window(10)
            .into_iter()
            .map(|(n, e)| (n, e.was_advertised))
            .collect();
        assert_eq!(window, vec![(p(1), false), (p(2), true)]);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn a_prefix_sent_and_marked_again_goes_to_the_back() {
        let mut set = DirtySet::default();
        set.mark(p(1), false);
        set.mark(p(2), false);
        set.remove(&p(1));
        set.mark(p(1), true);
        let window: Vec<_> = set.window(10).into_iter().map(|(n, _)| n).collect();
        assert_eq!(window, vec![p(2), p(1)]);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn the_order_list_stays_bounded_by_what_is_pending() {
        let mut set = DirtySet::default();
        for round in 0..1_000_u32 {
            let i = u8::try_from(round % 7).unwrap();
            set.mark(p(i), false);
            set.remove(&p(i));
            assert!(set.order_len() <= 2 * set.len() + 65, "{}", set.order_len());
        }
        assert!(set.is_empty());
        assert!(set.window(10).is_empty());
    }

    /// How many records of a pending set's lists one call may look at, entries
    /// table room freed in place counted too, whatever the number pending:
    /// one record to add, move or remove, and one binary search of the batch
    /// times when the age is read, each counted once.
    const MOST_PER_CALL: usize = 4;

    /// Enough pending prefixes that a pass over them, or freeing their room,
    /// stands out from any constant: some ten times `HOLD_PREFIXES`.
    const MANY: u32 = 50_000;

    fn host(i: u32) -> Nlri<Ipv4Addr> {
        Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
    }

    /// Review of #286 (the pauses after #674): once stale records outnumbered
    /// live ones two to one, the next mark or removal rebuilt the order, or
    /// the lane of those put ahead, from all of its records; and when the set
    /// emptied, its entries table, sized to the most that was ever pending,
    /// was freed there. Both under the state lock, outside `HoldBudget`, in
    /// one call whose cost grew with the backlog. Each call now looks at its
    /// own record, and the age at one search.
    ///
    /// The set drains in the order that left the most stale records before:
    /// the newest first, the oldest kept until last but one, with some put
    /// ahead and some set aside, each in a batch of its own. After every
    /// removal the age read is the time of the oldest pending prefix's batch,
    /// derived here from the marks, not from the set.
    #[test]
    fn a_pending_set_drains_at_the_same_cost_however_many_are_pending() {
        let mut set = DirtySet::default();
        let t0 = Instant::now();
        let at = |i: u32| t0 + Duration::from_micros(u64::from(i));
        for i in 0..MANY {
            set.begin_batch(at(i));
            set.mark(host(i), false);
            match i % 10 {
                3 => set.put_ahead(&host(i)),
                7 => set.set_aside(&host(i)),
                9 if i % 20 == 9 => {
                    set.set_aside(&host(i));
                    set.offer_again(&host(i));
                }
                _ => {}
            }
        }
        let last = MANY - 1;
        let order = (1..last).rev().chain([0, last]);
        pending_trace::take();
        let mut most = 0;
        for (left, i) in order.enumerate() {
            set.remove(&host(i));
            let oldest = match MANY - 1 - u32::try_from(left).unwrap() {
                0 => None,
                1 => Some(at(last)),
                _ => Some(t0),
            };
            assert_eq!(set.oldest_marked_at(), oldest, "after {i} went");
            most = most.max(pending_trace::take());
        }
        assert!(set.is_empty());
        assert!(
            most <= MOST_PER_CALL,
            "one call did {most} units of work with up to {MANY} pending"
        );
    }

    /// `SeqOrder` against a plain ordered map, the oracle: inserts in rising
    /// `seq` with gaps, removals from the front, the back and the middle,
    /// emptied blocks, horizons inside a block and between blocks. After
    /// every step the records, the first and the length agree, and every
    /// record left is in a block that has one.
    #[test]
    fn the_mark_order_agrees_with_an_ordered_map() {
        let mut order = SeqOrder::<Ipv4Addr>::default();
        let mut oracle = BTreeMap::new();
        let mut state = 0x2545_f491_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut seq = 0;
        for step in 0..20_000_u32 {
            let roll = next() % 10;
            if roll < 5 || oracle.is_empty() {
                seq += 1 + next() % 3;
                order.insert(seq, host(step));
                oracle.insert(seq, host(step));
            } else {
                let keys: Vec<u64> = oracle.keys().copied().collect();
                let at = match roll {
                    5 | 6 => 0,
                    7 => keys.len() - 1,
                    _ => usize::try_from(next()).unwrap() % keys.len(),
                };
                order.remove(keys[at]);
                oracle.remove(&keys[at]);
            }
            assert_eq!(order.len(), oracle.len());
            assert_eq!(order.first(), oracle.keys().next().copied());
            assert!(
                order.blocks.values().all(|b| b.live != 0),
                "an empty block kept"
            );
            if step % 97 == 0 {
                let before = seq.saturating_sub(next() % 40);
                let got: Vec<_> = order.iter_before(Some(before)).collect();
                let want: Vec<_> = oracle.range(..before).map(|(&s, &n)| (s, n)).collect();
                assert_eq!(got, want, "step {step}");
                let all: Vec<_> = order.iter_before(None).collect();
                assert_eq!(
                    all,
                    oracle.iter().map(|(&s, &n)| (s, n)).collect::<Vec<_>>()
                );
            }
        }
    }

    /// Review of #286: the entries table of a large set that empties is kept
    /// for the pump to free off the state lock (`PeerQueue::take_pending_spare`),
    /// once, not freed in place; a table of one segment is kept for reuse.
    #[test]
    fn an_emptied_set_keeps_its_storage_for_the_pump() {
        let mut set = DirtySet::<Ipv4Addr>::default();
        for i in 0..MANY {
            set.mark(host(i), false);
        }
        for i in 0..MANY {
            set.remove(&host(i));
        }
        assert!(set.is_empty());
        let spare = set.take_spare();
        let least = (MANY as usize).div_ceil(ironbgp_rib::growing::SEGMENT_ENTRIES);
        assert!(
            spare.segments() >= least,
            "the storage of {MANY} entries, at least {least} segments, was freed in place"
        );
        assert!(set.take_spare().is_empty(), "kept once");
        set.mark(host(1), false);
        set.remove(&host(1));
        assert!(set.take_spare().is_empty(), "one segment is kept for reuse");
    }

    /// Negative controls: with the order rebuilt as the set drains, or the
    /// storage of an emptied set freed in place, the checks above fail.
    #[test]
    fn the_pending_cost_checks_fail_with_a_rebuild_or_a_free_in_place() {
        use super::super::mutants::{self, Mutant};
        for (mutant, check) in [
            (
                Mutant::PendingRebuiltOnDrain,
                a_pending_set_drains_at_the_same_cost_however_many_are_pending as fn(),
            ),
            (
                Mutant::PendingDroppedInPlace,
                a_pending_set_drains_at_the_same_cost_however_many_are_pending,
            ),
            (
                Mutant::PendingDroppedInPlace,
                an_emptied_set_keeps_its_storage_for_the_pump,
            ),
        ] {
            let _on = mutants::activate(mutant);
            let failed = std::panic::catch_unwind(check).is_err();
            assert!(failed, "the check passed with {mutant:?}");
        }
    }

    /// RFC 4724 §2: after the initial update, not before, and once.
    #[test]
    fn end_of_rib_waits_for_the_initial_walk_only() {
        let mut family = FamilyQueue::<Ipv4Addr>::default();
        assert!(!family.end_of_rib_ready(), "no walk yet");
        family.start_initial_walk(Some(p(9)));
        family.mark_walked(p(1), false);
        family.mark_walked(p(2), false);
        assert!(!family.end_of_rib_ready(), "the walk is not over");
        family.walk.as_mut().unwrap().cursor = Some(p(2));
        family.finish_walk(Some(p(9)));
        assert!(family.walk.is_none());
        family.mark_change(p(3)); // a change after the walk
        assert!(!family.end_of_rib_ready());
        family.remove(&p(2));
        assert!(!family.end_of_rib_ready());
        family.remove(&p(1));
        assert!(family.end_of_rib_ready(), "p(3) came after the walk");
        // A prefix of the walk changed again after it was sent comes after
        // the walk too.
        family.mark_change(p(1));
        assert!(family.end_of_rib_ready());
        family.end_of_rib = EndOfRib::Sent;
        family.start_initial_walk(Some(p(9)));
        assert_eq!(family.end_of_rib, EndOfRib::Sent, "only once per session");
        assert!(family.walk.is_none(), "one initial walk per session");
        assert!(!family.end_of_rib_ready());
    }

    /// A queue whose initial walk is over and whose End-of-RIB awaits the
    /// replay.
    fn awaiting_replay() -> FamilyQueue<Ipv4Addr> {
        let mut family = FamilyQueue::<Ipv4Addr> {
            awaiting_replay: true,
            ..FamilyQueue::default()
        };
        family.start_initial_walk(None);
        family.finish_walk(None);
        family
    }

    /// ADR-062, the Codex finding on PR #467: a controller update to a prefix
    /// an export policy re-evaluation has queued joins that entry; End-of-RIB
    /// after `CompleteReplay` must still wait for it.
    #[test]
    fn a_change_absorbed_by_a_walked_entry_holds_end_of_rib() {
        let mut family = awaiting_replay();
        family.request_walk(WalkMode::Reevaluate, Some(p(9)));
        family.mark_walked(p(1), false);
        family.finish_walk(Some(p(9)));
        family.mark_change(p(1));
        assert!(!family.changes.contains(&p(1)), "absorbed");
        family.release_end_of_rib();
        assert!(!family.end_of_rib_ready(), "p(1) is unsent");
        assert_eq!(family.window(Work::Walk, 8).len(), 1, "and may go first");
        family.remove(&p(1));
        assert!(family.end_of_rib_ready());
    }

    /// ADR-062: a pass asked for before `CompleteReplay` owes what it has yet
    /// to visit, so End-of-RIB waits for it to end and for what it marks,
    /// even after the call, including a prefix it reaches while that is
    /// pending as a change made after the call. A pass asked for after the
    /// call does not hold End-of-RIB back.
    #[test]
    fn a_pass_asked_for_before_complete_replay_holds_end_of_rib() {
        let mut family = awaiting_replay();
        family.request_walk(WalkMode::Reevaluate, Some(p(9)));
        family.release_end_of_rib();
        assert!(!family.end_of_rib_ready(), "the pass has yet to visit");
        family.mark_change(p(2)); // after the call
        family.mark_walked(p(1), false);
        family.mark_walked(p(2), false);
        assert!(family.walked.contains(&p(2)), "the pass owes it");
        family.finish_walk(Some(p(9)));
        // A pass after the call, which marks p(3).
        family.request_walk(WalkMode::Reevaluate, Some(p(9)));
        family.mark_walked(p(3), false);
        assert!(!family.end_of_rib_ready(), "p(1) and p(2) are unsent");
        let window: Vec<_> = family
            .window(Work::Walk, 8)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(window, [p(1), p(2)], "not the later pass's p(3)");
        family.remove(&p(1));
        family.remove(&p(2));
        assert!(family.end_of_rib_ready(), "p(3) does not hold it back");
    }

    /// ADR-062: while the controller has not declared the replay complete,
    /// End-of-RIB is owed but neither sent nor counted as work (a session
    /// with nothing else to send must not be pumped for it forever), and a
    /// follow-up pass's prefixes are not held behind it.
    #[test]
    fn end_of_rib_awaiting_the_replay_is_not_ready_and_not_work() {
        let mut family = FamilyQueue::<Ipv4Addr> {
            awaiting_replay: true,
            ..FamilyQueue::default()
        };
        family.start_initial_walk(Some(p(9)));
        family.mark_walked(p(1), false);
        family.walk.as_mut().unwrap().cursor = Some(p(9));
        family.finish_walk(Some(p(9)));
        family.request_walk(WalkMode::Refresh, Some(p(9)));
        family.walk.as_mut().unwrap().cursor = Some(p(9));
        family.mark_walked(p(2), false);
        family.finish_walk(Some(p(9)));
        assert!(matches!(family.end_of_rib, EndOfRib::Due { .. }));

        let window: Vec<_> = family
            .window(Work::Walk, 10)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(window, vec![p(1), p(2)], "the refresh is not held back");
        family.remove(&p(1));
        family.remove(&p(2));
        assert!(!family.end_of_rib_ready(), "the replay is not complete");
        assert!(!family.has_work(), "nothing to send until it is");

        family.release_end_of_rib();
        assert!(family.has_work());
        assert!(family.end_of_rib_ready(), "then End-of-RIB goes at once");
    }

    /// ADR-062's ordering invariant: End-of-RIB is never ready while a prefix
    /// whose latest change was accepted before `CompleteReplay` is unsent, or
    /// a pass asked for before the call (an export policy re-evaluation) has
    /// yet to visit its range, whichever path holds the prefix: a later
    /// change, a walk, or a change absorbed into a walk's entry. And
    /// End-of-RIB is held back by nothing else: once nothing owed since
    /// before the call is unsent it is ready, and while it waits on walked
    /// prefixes the walk's window offers them (no stall).
    ///
    /// The oracle is the test's own model: per pending prefix, whether it
    /// must go before End-of-RIB (its latest change was before the call, or a
    /// pass asked for before the call found it owed) and whether it has been
    /// owed since before the call (or by such a pass); and the phase each
    /// pass was asked for in. Rounds mix changes, passes over several steps,
    /// sends in random order and the call at a random point.
    #[test]
    fn end_of_rib_follows_every_change_accepted_before_complete_replay() {
        #[derive(Default)]
        struct Pending {
            required: bool,
            covered: bool,
        }
        // A small linear congruential generator: deterministic, no crate.
        let mut state = 0x2545_f491_u64;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).unwrap() % bound
        };
        let end = Some(p(31));
        for round in 0..3_000 {
            let mut family = FamilyQueue::<Ipv4Addr> {
                awaiting_replay: true,
                ..FamilyQueue::default()
            };
            family.start_initial_walk(None);
            family.finish_walk(None);
            let mut model: std::collections::HashMap<Nlri<Ipv4Addr>, Pending> =
                std::collections::HashMap::new();
            // Per pass under way and queued: asked for before the call?
            let (mut running, mut queued): (Option<bool>, Option<bool>) = (None, None);
            let mut before = true;
            let call_at = next(60);
            for step in 0..80 {
                if step == call_at {
                    family.release_end_of_rib();
                    before = false;
                }
                match next(7) {
                    // A change from the controller.
                    0 | 1 => {
                        let nlri = p(u8::try_from(next(32)).unwrap());
                        family.mark_change(nlri);
                        let e = model.entry(nlri).or_default();
                        e.required = before;
                        e.covered |= before;
                    }
                    // A pass (export policy re-evaluation) is asked for.
                    2 => {
                        family.request_walk(WalkMode::Reevaluate, end);
                        if running.is_none() {
                            running = Some(before);
                        } else {
                            queued = Some(queued.unwrap_or(false) || before);
                        }
                    }
                    // The pass under way finds prefixes owed, and may end.
                    3 => {
                        if let Some(covered) = running {
                            for _ in 0..next(4) {
                                let nlri = p(u8::try_from(next(32)).unwrap());
                                family.mark_walked(nlri, true);
                                let e = model.entry(nlri).or_default();
                                e.required |= covered;
                                e.covered |= covered;
                            }
                            if next(2) == 0 {
                                family.finish_walk(end);
                                running = queued.take();
                            }
                        }
                    }
                    // The pump sends a pending prefix.
                    _ => {
                        let mut keys: Vec<_> = model.keys().copied().collect();
                        keys.sort_unstable();
                        if !keys.is_empty() {
                            let nlri = keys[next(keys.len())];
                            family.remove(&nlri);
                            model.remove(&nlri);
                        }
                    }
                }
                if before {
                    assert!(!family.end_of_rib_ready(), "round {round}: awaiting");
                    continue;
                }
                let ready = family.end_of_rib_ready();
                let required = model.values().filter(|e| e.required).count();
                let passes = [running, queued]
                    .into_iter()
                    .flatten()
                    .filter(|&c| c)
                    .count();
                assert!(
                    !ready || (required == 0 && passes == 0),
                    "round {round} step {step}: End-of-RIB ready with {required} prefixes \
                     owed from before the call unsent and {passes} passes asked for \
                     before it open"
                );
                let covered = model.values().filter(|e| e.covered).count();
                assert!(
                    ready || covered > 0 || passes > 0,
                    "round {round} step {step}: End-of-RIB held back by nothing"
                );
                // The pump chooses by `can_send`, and sends from `window`:
                // they must agree, or it chooses work it cannot send.
                for work in [Work::Walk, Work::Later] {
                    assert_eq!(
                        family.can_send(work),
                        !family.window(work, 64).is_empty(),
                        "round {round} step {step}: {work:?}"
                    );
                }
                // While End-of-RIB waits, the pump can always go on: send
                // something, or step a pass that is under way.
                assert!(
                    ready
                        || family.can_send(Work::Walk)
                        || family.can_send(Work::Later)
                        || family.walk.is_some(),
                    "round {round} step {step}: End-of-RIB waits on prefixes \
                     the pump cannot send"
                );
            }
        }
    }

    /// A change the initial walk has yet to reach is a change like any
    /// other: marked at once, so a route made during a dump does not wait
    /// for the walk. When the walk reaches it, it does not send it again: if
    /// the change's UPDATE is still pending it moves to the walk's set, to go
    /// before End-of-RIB; if it has gone, the walk skips it. A change the
    /// walk has passed is a later change; one it has marked and not yet sent
    /// stays where it is.
    #[test]
    fn a_change_ahead_of_the_initial_walk_is_sent_once_and_does_not_wait() {
        let names =
            |w: Vec<(Nlri<Ipv4Addr>, Entry)>| w.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        let mut family = FamilyQueue::<Ipv4Addr>::default();
        family.start_initial_walk(Some(p(9)));
        for i in 1..=3 {
            family.mark_walked(p(i), false);
        }
        family.walk.as_mut().unwrap().cursor = Some(p(3));
        family.mark_change(p(7)); // ahead
        family.mark_change(p(8)); // ahead
        family.mark_change(p(200)); // beyond the walk's end: added since it began
        family.mark_change(Nlri::new(Ipv4Addr::new(10, 3, 9, 9), 16).unwrap()); // p(3), spelled otherwise
        family.mark_change(p(2)); // marked by the walk, not yet sent
        assert_eq!(
            names(family.window(Work::Later, 10)),
            vec![p(7), p(8), p(200)]
        );
        let ahead = family.window(Work::Later, 10);
        assert!(
            !ahead[0].1.was_advertised,
            "the peer was sent nothing for a prefix ahead of the initial walk"
        );
        family.remove(&p(7)); // sent
        family.mark_change(p(7)); // and changed again
        assert!(
            family
                .changes
                .window(10)
                .iter()
                .any(|(n, e)| *n == p(7) && e.was_advertised),
            "now it holds it"
        );
        family.remove(&p(7)); // sent again
        family.remove(&p(1)); // sent
        family.mark_change(p(1)); // and changed again
        assert_eq!(names(family.window(Work::Walk, 10)), vec![p(2), p(3)]);
        // The walk reaches p(7), sent: nothing more; and p(8), still pending:
        // it joins the walk's set, ahead of End-of-RIB.
        assert!(family.reach_changed_ahead(p(7)));
        assert!(family.reach_changed_ahead(p(8)));
        assert!(
            !family.reach_changed_ahead(p(5)),
            "unchanged: the walk evaluates it"
        );
        assert_eq!(names(family.window(Work::Walk, 10)), vec![p(2), p(3), p(8)]);
        assert_eq!(names(family.window(Work::Later, 10)), vec![p(200), p(1)]);
        family.finish_walk(Some(p(9)));
        assert!(family.changed_ahead.is_empty());
        family.mark_change(p(7));
        assert_eq!(
            names(family.window(Work::Later, 10)),
            vec![p(200), p(1), p(7)]
        );
    }

    /// RFC 2918 §4 (#281 amendment 5): a refresh during a pass is a follow-up
    /// pass from the start, not the rest of this one. Several coalesce into
    /// one, and a refresh covers a re-evaluation.
    #[test]
    fn a_refresh_during_a_walk_is_a_follow_up_pass_from_the_start() {
        let mut family = FamilyQueue::<Ipv4Addr>::default();
        family.start_initial_walk(Some(p(9)));
        family.walk.as_mut().unwrap().cursor = Some(p(4));
        family.request_walk(WalkMode::Reevaluate, Some(p(9)));
        assert_eq!(family.follow_up, Some(WalkMode::Reevaluate));
        family.request_walk(WalkMode::Refresh, Some(p(9)));
        family.request_walk(WalkMode::Reevaluate, Some(p(9)));
        assert_eq!(family.follow_up, Some(WalkMode::Refresh));
        assert_eq!(family.walk.unwrap().cursor, Some(p(4)), "the walk goes on");
        family.finish_walk(Some(p(9)));
        assert!(matches!(family.end_of_rib, EndOfRib::Due { .. }));
        let walk = family.walk.unwrap();
        assert_eq!((walk.mode, walk.cursor), (WalkMode::Refresh, None));
        assert_eq!(family.follow_up, None);
        family.finish_walk(Some(p(9)));
        assert!(family.walk.is_none());
        family.request_walk(WalkMode::Refresh, Some(p(9)));
        assert_eq!(
            family.walk.unwrap().mode,
            WalkMode::Refresh,
            "none under way: at once"
        );
    }

    /// Bounded memory: once a burst has been sent, the set gives back what
    /// it took for it.
    #[test]
    fn an_emptied_set_gives_its_memory_back() {
        let mut set = DirtySet::<Ipv4Addr>::default();
        let burst: Vec<_> = (0..100_000_u32)
            .map(|i| Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap())
            .collect();
        for &nlri in &burst {
            set.mark(nlri, false);
        }
        assert!(set.entries.capacity() >= 100_000);
        for nlri in &burst {
            set.remove(nlri);
        }
        assert!(set.is_empty());
        assert!(
            set.entries.capacity() <= 1024,
            "kept {} entries' room",
            set.entries.capacity(),
        );
        assert!(set.take_spare().segments() > 1, "handed to the pump");
        // And it still works, in order, after.
        set.mark(burst[1], false);
        set.mark(burst[0], false);
        assert_eq!(set.window(10).len(), 2);
        assert_eq!(set.oldest_seq(), Some(100_000));
    }

    #[test]
    fn the_oldest_mark_time_follows_the_front() {
        let mut set = DirtySet::default();
        let t0 = Instant::now();
        let t1 = t0 + std::time::Duration::from_secs(1);
        set.begin_batch(t0);
        set.mark(p(1), false);
        set.begin_batch(t1);
        set.mark(p(2), false);
        assert_eq!(set.oldest_marked_at(), Some(t0));
        set.remove(&p(1));
        assert_eq!(set.oldest_marked_at(), Some(t1));
        set.remove(&p(2));
        assert_eq!(set.oldest_marked_at(), None);
    }
}
