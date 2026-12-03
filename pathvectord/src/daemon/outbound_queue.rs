//! What each Established session still owes its peer, per address family.
//!
//! # State contract (#281)
//!
//! - **Desired state.** A peer's Adj-RIB-Out (`adj_ribs_out*`) is what the
//!   peer is to hold: every producer (UPDATE processing, origination, export
//!   and import policy changes, Graceful Restart, the initial dump, ROUTE-
//!   REFRESH, deferral release) changes it at once, under the state lock.
//! - **Pending work.** A [`DirtySet`] lists the prefixes whose state at the
//!   peer may differ from the Adj-RIB-Out, in the order they were first marked,
//!   each with whether the peer held the prefix when it was marked
//!   ([`Entry::was_advertised`]). A prefix is listed once however often it
//!   changes before it is sent.
//! - **Built at send time.** The UPDATE for a prefix is built from the
//!   Adj-RIB-Out as it is when the UPDATE is handed to the session, never from
//!   a copy taken when the prefix was marked: announce what the Adj-RIB-Out
//!   holds; else withdraw, if the peer held the prefix; else send nothing. So a
//!   change that comes while the prefix is waiting is not overwritten by an
//!   older version of it (RFC 4271 §3.1: a peer keeps the route it was sent
//!   last).
//! - **Removed only once accepted.** A prefix leaves the set only when the
//!   session's queue has accepted the UPDATE that carries it. A full queue
//!   (`TrySendError::Full`) means wait, with everything still pending. A
//!   closed one (`TrySendError::Closed`) means that session is over: its work
//!   is dropped, as the session's own routes are (RFC 4271 §3.1), and the next
//!   session starts from a fresh dump.
//! - **One session.** A [`PeerQueue`] belongs to one Established session
//!   ([`PeerQueue::generation`]) and to that session's UPDATE queue
//!   (`pathvector_session::transport::UpdateSender`): it is made when the
//!   session is Established and dropped when it ends. Nothing marked for one
//!   session, no End-of-RIB state and no wake-up, outlives it.
//! - **End-of-RIB.** Once per session and family (RFC 4724 §2: "the completion
//!   of the initial routing update after the session is established"), after
//!   every prefix of the initial dump has been sent ([`EndOfRib::Due`]), and
//!   then at once (§4: it "MUST be sent ... once it completes the initial
//!   routing update"): it is the family's next UPDATE, ahead of any later
//!   change still pending, or the session's next once there is room.
//! - **Later changes are not held back by the dump.** While End-of-RIB is
//!   owed, a change marked after the dump does not wait for the whole initial
//!   update (some 11 s for 3M routes): the initial update and later changes
//!   share the session's queue ([`Work`]). While both are pending, every
//!   [`INITIAL_RUN`] (3) initial-update UPDATEs, of either family, are
//!   followed by one of later changes ([`PeerQueue::initial_run`]); while only
//!   one is pending it gets all the room, and the first later change after a
//!   quiet spell goes next. So a later change reaches the session's queue
//!   behind at most 3 initial-update UPDATEs per later-change UPDATE ahead of
//!   it, while the dump keeps at least three quarters of the room: it is
//!   slowed by at most a third, and only while later changes are pending.
//!   A blocking controller's changes are a few prefixes each, so they cost
//!   the dump little and do not wait for it. The share is counted in UPDATEs,
//!   across pumps, so it holds however little room each pump finds. A prefix
//!   has one entry: a prefix of the initial update changed before it is sent
//!   is sent once, in the initial update, as the Adj-RIB-Out then holds it;
//!   one changed after it is sent is a later change. No prefix is sent twice
//!   for one change, or out of order.
//! - **Both families get their turns.** Each kind of work keeps its own
//!   rotation between the families ([`PeerQueue::next_first`]): a turn starts
//!   with the family that was not served last in a turn of that kind. A later
//!   turn sends one UPDATE, so while both families have later changes pending
//!   they get every other later-change UPDATE, whichever family is dumping:
//!   a family's later changes wait at most one later-change UPDATE of the
//!   other's, so at most 2 × 4 UPDATEs. Nothing else steers the rotation: it
//!   moves only when a family is served, never by turn or pump, so neither
//!   the room each pump finds nor the order of the turns can lock one family
//!   out. The rotation and the share are per session.
//! - **Bounded.** A set holds at most one entry per prefix of the table and of
//!   the Adj-RIB-Out, and its order list at most a constant factor more
//!   ([`DirtySet::compact`]).
//!
//! The pump that sends this work is in `pump.rs`.

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Instant;

use pathvector_types::{IpAddress, Nlri};

/// One pending prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Its place in the order of first marks.
    seq: u64,
    /// Whether the peer held the prefix when it was first marked: if the
    /// Adj-RIB-Out no longer does when the UPDATE is built, a withdrawal is
    /// owed only then.
    ///
    /// Exact for the initial dump, whose peer holds nothing. Elsewhere it may
    /// be `true` when unknown (a prefix announced for what may be the first
    /// time): withdrawing a prefix the peer does not hold changes nothing at
    /// the peer (RFC 4271 §3.1), whereas failing to withdraw one it holds
    /// leaves a stale route.
    pub(crate) was_advertised: bool,
}

/// The prefixes of one family whose state at the peer may differ from the
/// Adj-RIB-Out. See the module documentation.
#[derive(Debug)]
pub(crate) struct DirtySet<A: IpAddress> {
    /// Prefixes in the order first marked. An item whose entry is gone, or has
    /// another `seq`, is stale and skipped.
    order: VecDeque<(u64, Nlri<A>)>,
    entries: HashMap<Nlri<A>, Entry>,
    next_seq: u64,
    /// When marks were made: the first `seq` of each batch, and its time. For
    /// the age of the oldest pending prefix without a time per prefix.
    marked_at: VecDeque<(u64, Instant)>,
}

impl<A: IpAddress> Default for DirtySet<A> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            next_seq: 0,
            marked_at: VecDeque::new(),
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
            },
        );
        self.order.push_back((seq, nlri));
        self.compact();
    }

    /// Takes `nlri` out: its UPDATE was accepted, or none is owed.
    pub(crate) fn remove(&mut self, nlri: &Nlri<A>) -> Option<Entry> {
        let removed = self.entries.remove(nlri);
        self.compact();
        removed
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, nlri: &Nlri<A>) -> bool {
        self.entries.contains_key(nlri)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The `seq` the next new mark gets: every prefix marked so far has a
    /// lower one.
    pub(crate) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    fn is_live(&self, seq: u64, nlri: &Nlri<A>) -> bool {
        self.entries.get(nlri).is_some_and(|e| e.seq == seq)
    }

    /// Drops stale items from the front of the order.
    fn trim_front(&mut self) {
        while let Some(&(seq, nlri)) = self.order.front() {
            if self.is_live(seq, &nlri) {
                break;
            }
            self.order.pop_front();
        }
        let front = self.order.front().map_or(self.next_seq, |&(seq, _)| seq);
        // Keep the checkpoint that covers `front`.
        while self.marked_at.len() > 1 && self.marked_at[1].0 <= front {
            self.marked_at.pop_front();
        }
        if self.entries.is_empty() {
            self.marked_at.clear();
        }
    }

    /// The lowest `seq` still pending.
    pub(crate) fn oldest_seq(&mut self) -> Option<u64> {
        self.trim_front();
        self.order.front().map(|&(seq, _)| seq)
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
        self.window_range(n, 0, None)
    }

    /// Up to `n` pending prefixes, oldest first, with their entries, of those
    /// marked from `from` on and, if `before` is given, before it. The order
    /// is by `seq`, so these are a run of it, found by binary search. They
    /// stay pending.
    pub(crate) fn window_range(
        &mut self,
        n: usize,
        from: u64,
        before: Option<u64>,
    ) -> Vec<(Nlri<A>, Entry)> {
        self.trim_front();
        let start = self.order.partition_point(|&(seq, _)| seq < from);
        self.order
            .range(start..)
            .take_while(|&&(seq, _)| before.is_none_or(|before| seq < before))
            .filter_map(|&(seq, nlri)| {
                self.entries
                    .get(&nlri)
                    .filter(|e| e.seq == seq)
                    .map(|&e| (nlri, e))
            })
            .take(n)
            .collect()
    }

    /// Rebuilds the order without stale items once they outnumber live ones, so
    /// it stays within a constant factor of the number pending.
    fn compact(&mut self) {
        if self.order.len() > 2 * self.entries.len() + 64 {
            let entries = &self.entries;
            self.order
                .retain(|&(seq, nlri)| entries.get(&nlri).is_some_and(|e| e.seq == seq));
        }
    }

    /// The length of the order list, stale items included.
    #[cfg(test)]
    pub(crate) fn order_len(&self) -> usize {
        self.order.len()
    }
}

/// Where a session is with one family's End-of-RIB (RFC 4724 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndOfRib {
    /// No initial dump has been made for the family yet (it may be deferred,
    /// RFC 4724 §4.1, or not negotiated).
    NotDue,
    /// Owed once no prefix marked before `seq` is pending: the initial dump
    /// marked every prefix with a lower one.
    Due {
        after: u64,
    },
    Sent,
}

/// Which of a family's pending prefixes: while End-of-RIB is owed, those the
/// initial dump marked and those marked after it are served in turn
/// ([`PeerQueue::initial_run`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    /// The initial update: what the dump marked, while End-of-RIB is owed.
    Initial,
    /// Everything else: changes marked after the dump, and, once End-of-RIB
    /// is no longer owed, all that is pending.
    Later,
}

/// One family's share of a [`PeerQueue`].
#[derive(Debug)]
pub(crate) struct FamilyQueue<A: IpAddress> {
    pub(crate) dirty: DirtySet<A>,
    pub(crate) end_of_rib: EndOfRib,
    /// Prefixes per UPDATE in the last pump, to size the next one's window.
    pub(crate) prefixes_per_update: usize,
    /// While End-of-RIB is owed: every prefix marked after the dump with a
    /// lower `seq` than this has been sent. Saves scanning them again.
    later_from: u64,
}

impl<A: IpAddress> Default for FamilyQueue<A> {
    fn default() -> Self {
        Self {
            dirty: DirtySet::default(),
            end_of_rib: EndOfRib::NotDue,
            prefixes_per_update: 1,
            later_from: 0,
        }
    }
}

impl<A: IpAddress> FamilyQueue<A> {
    /// The initial dump has marked every prefix it will: End-of-RIB follows
    /// them. Only the first call per session counts.
    pub(crate) fn initial_dump_marked(&mut self) {
        if self.end_of_rib == EndOfRib::NotDue {
            self.end_of_rib = EndOfRib::Due {
                after: self.dirty.next_seq(),
            };
        }
    }

    /// Whether End-of-RIB may go now: it is owed, and nothing the initial dump
    /// marked is still pending.
    pub(crate) fn end_of_rib_ready(&mut self) -> bool {
        match self.end_of_rib {
            EndOfRib::Due { after } => self.dirty.oldest_seq().is_none_or(|seq| seq >= after),
            EndOfRib::NotDue | EndOfRib::Sent => false,
        }
    }

    /// Up to `n` pending prefixes of `work`, oldest first. They stay pending.
    ///
    /// A prefix has one entry, so it is in one of the two however often it
    /// changes: a prefix of the initial update changed before it is sent is
    /// sent once, in the initial update, as it is then.
    pub(crate) fn window(&mut self, work: Work, n: usize) -> Vec<(Nlri<A>, Entry)> {
        match (work, self.end_of_rib) {
            (Work::Initial, EndOfRib::Due { after }) => self.dirty.window_range(n, 0, Some(after)),
            (Work::Initial, EndOfRib::NotDue | EndOfRib::Sent) => Vec::new(),
            (Work::Later, EndOfRib::Due { after }) => {
                let window = self.dirty.window_range(n, self.later_from.max(after), None);
                // Every item before the first pending one is stale for good:
                // a `seq` is never given out twice.
                self.later_from = window
                    .first()
                    .map_or_else(|| self.dirty.next_seq(), |(_, e)| e.seq);
                window
            }
            (Work::Later, EndOfRib::NotDue | EndOfRib::Sent) => self.dirty.window_range(n, 0, None),
        }
    }

    /// Whether any prefix of `work` is pending.
    pub(crate) fn has(&mut self, work: Work) -> bool {
        !self.window(work, 1).is_empty()
    }

    /// Whether anything is owed: a prefix, or End-of-RIB.
    pub(crate) fn has_work(&self) -> bool {
        !self.dirty.is_empty() || matches!(self.end_of_rib, EndOfRib::Due { .. })
    }
}

/// While both are pending, how many initial-update UPDATEs a session is sent
/// for each UPDATE of later changes. See [`PeerQueue::initial_run`].
pub(crate) const INITIAL_RUN: usize = 3;

/// What one Established session still owes its peer. See the module
/// documentation.
#[derive(Debug)]
pub(crate) struct PeerQueue {
    /// Which session this is: a number no earlier session of any peer had.
    pub(crate) generation: u64,
    /// When the session was Established, for the time to each End-of-RIB.
    pub(crate) established_at: Instant,
    pub(crate) v4: FamilyQueue<Ipv4Addr>,
    pub(crate) v6: FamilyQueue<Ipv6Addr>,
    /// A wait for room in the session's queue is registered with the event
    /// loop and has not fired yet.
    pub(crate) waiting: bool,
    /// Per [`Work`] kind, whether its next turn serves IPv6 first: the
    /// family that was not served last in a turn of that kind. See
    /// [`PeerQueue::next_first`].
    v6_first: [bool; 2],
    /// Initial-update UPDATEs sent, across both families, since the last
    /// UPDATE of later changes. While both are pending, later changes get the
    /// next UPDATE once this reaches [`INITIAL_RUN`]; while none are pending
    /// it stays there, so the first change after a quiet spell goes next.
    pub(crate) initial_run: usize,
    /// The session's queue was found closed: the session is over, and what it
    /// was owed has been dropped.
    pub(crate) closed: bool,
}

impl PeerQueue {
    pub(crate) fn new(generation: u64, established_at: Instant) -> Self {
        Self {
            generation,
            established_at,
            v4: FamilyQueue::default(),
            v6: FamilyQueue::default(),
            waiting: false,
            v6_first: [false; 2],
            initial_run: INITIAL_RUN,
            closed: false,
        }
    }

    /// Whether a turn of `work` serves IPv6 first.
    pub(crate) fn v6_first(&self, work: Work) -> bool {
        self.v6_first[work as usize]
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
            self.v6_first[work as usize] = !last_v6;
        }
    }

    pub(crate) fn has_work(&self) -> bool {
        !self.closed && (self.v4.has_work() || self.v6.has_work())
    }

    /// The session is over: drop what it was owed.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.v4 = FamilyQueue::default();
        self.v6 = FamilyQueue::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(i: u8) -> Nlri<Ipv4Addr> {
        Nlri::new(Ipv4Addr::new(10, i, 0, 0), 16).unwrap()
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

    /// RFC 4724 §2: after the initial update, not before, and once.
    #[test]
    fn end_of_rib_waits_for_the_initial_dump_only() {
        let mut family = FamilyQueue::<Ipv4Addr>::default();
        assert!(!family.end_of_rib_ready(), "no dump yet");
        family.dirty.mark(p(1), false);
        family.dirty.mark(p(2), false);
        family.initial_dump_marked();
        family.dirty.mark(p(3), true); // a change after the dump
        assert!(!family.end_of_rib_ready());
        family.dirty.remove(&p(2));
        assert!(!family.end_of_rib_ready());
        family.dirty.remove(&p(1));
        assert!(family.end_of_rib_ready(), "p(3) came after the dump");
        // A prefix of the dump marked again after it was sent comes after the
        // dump too.
        family.dirty.mark(p(1), true);
        assert!(family.end_of_rib_ready());
        family.end_of_rib = EndOfRib::Sent;
        family.initial_dump_marked();
        assert_eq!(family.end_of_rib, EndOfRib::Sent, "only once per session");
        assert!(!family.end_of_rib_ready());
    }

    /// Each pending prefix is in one of the two windows, never both: one of
    /// the initial update changed before it is sent stays in it (sent once,
    /// as it is then); one sent and changed again is a later change.
    #[test]
    fn a_prefix_is_initial_or_later_never_both() {
        let names =
            |w: Vec<(Nlri<Ipv4Addr>, Entry)>| w.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        let mut family = FamilyQueue::<Ipv4Addr>::default();
        for i in 1..=3 {
            family.dirty.mark(p(i), false);
        }
        family.initial_dump_marked();
        family.dirty.mark(p(2), true); // changed before it was sent
        family.dirty.mark(p(9), true); // a new prefix
        family.dirty.remove(&p(1)); // sent
        family.dirty.mark(p(1), true); // and changed again
        assert_eq!(names(family.window(Work::Initial, 10)), vec![p(2), p(3)]);
        assert_eq!(names(family.window(Work::Later, 10)), vec![p(9), p(1)]);
        family.dirty.remove(&p(9));
        assert_eq!(names(family.window(Work::Later, 10)), vec![p(1)]);
        family.dirty.remove(&p(1));
        assert!(!family.has(Work::Later));
        family.dirty.mark(p(9), true);
        assert_eq!(names(family.window(Work::Later, 10)), vec![p(9)]);
        family.dirty.remove(&p(2));
        family.dirty.remove(&p(3));
        assert!(family.end_of_rib_ready());
        family.end_of_rib = EndOfRib::Sent;
        assert!(!family.has(Work::Initial));
        assert_eq!(names(family.window(Work::Later, 10)), vec![p(9)]);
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
