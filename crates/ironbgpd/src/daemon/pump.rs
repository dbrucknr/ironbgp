//! Sends each Established session what its [`PeerQueue`] owes, as fast as the
//! session's UPDATE queue takes it, in bounded holds of the state lock (#281).
//!
//! The pump runs under the state lock, never waits, and spawns nothing:
//!
//! - it marks what the coalescing buffers hold for the session, then puts as
//!   many UPDATEs on the session's queue as there is room for, building each
//!   from the Adj-RIB-Out at that moment (see `outbound_queue`);
//! - it steps the session's walks (`walk.rs`) only to keep what they have
//!   pending up to what their next share of the room can carry (a few
//!   UPDATEs' worth), so a walk advances as fast as the peer reads, and no
//!   faster, and a hold spends its budget sending as well as walking. With
//!   anything pending to send, a step gets at most half of what is left of the
//!   hold, and a later-change turn that is owed goes before any step: a step
//!   can visit only prefixes it need not send (export-rejected, or unchanged
//!   on re-evaluation), and must not take every hold until the walk ends;
//! - urgent changes (#789, ADR-122) get [`URGENT_RUN`] UPDATEs, and then
//!   everything below gets one, while both have something to send. The count
//!   is kept from one hold to the next. What an urgent withdrawal waits for
//!   goes in the urgent share, with it;
//! - of the rest, walked prefixes and later changes take turns: every [`WALK_RUN`] UPDATEs
//!   of walked prefixes, of either family, are followed by one of later
//!   changes, so neither waits for the other to run out. Withdrawals that wait
//!   for an overlapping route (`overlap.rs`, ADR-101) have every other turn of
//!   the later changes. Each End-of-RIB goes the moment the last prefix of its
//!   initial update is accepted, before anything else, urgent changes
//!   included (a window of them that carried that prefix is cut short there). Within each kind of turn the families take turns
//!   ([`PeerQueue::next_first`]);
//! - a peer with a `send_rate_limit` (ADR-123, [`SendLimit`]) is sent the rest, but
//!   for End-of-RIB, one UPDATE at a time and only while its limit allows. Its
//!   single changes go with the urgent ones, which never wait for the limit. When
//!   only the limit holds it back it asks to be woken once that is over, apart
//!   from any wait for room;
//! - it stops once its hold has done what [`HoldLimits`](super::outbound_queue::HoldLimits) allows (a time and
//!   a prefix count), or the session's queue is full. If work is left, it asks
//!   the event loop, through [`RoomRequests`], to wait for room
//!   ([`RoomRequest::wait`], at once if there is room already) and pump again,
//!   in a hold of its own: anyone waiting for the lock gets it in between.
//!   The event loop owns those waits, so they end with it (shutdown discards
//!   pending work, ADR-017), and a wait for a session that has ended resolves
//!   at once and is ignored ([`DaemonState::on_room`]);
//! - the event loop's heartbeat pumps every session with work left, so a lost
//!   wake-up delays sending by at most a heartbeat.
//!
//! # The flush rule (ADR-068)
//!
//! An UPDATE is *open* when its group (the withdrawals, or the announcements
//! with one set of attributes) ran out of prefixes while a prefix of the
//! family's longest length would still have fitted (one the group filled
//! exactly is full, not open). Every UPDATE goes as soon as it is built,
//! except one: an open UPDATE of walked prefixes is held back, its prefixes
//! left pending at the front of `walked`, when all of these hold:
//!
//! 1. it is the last UPDATE of its window;
//! 2. the family's walk is under way and what it marks next can join the
//!    window (End-of-RIB holds none of `walked` back:
//!    `FamilyQueue::walk_feeds_window`);
//! 3. it does not carry the oldest pending prefix of the window.
//!
//! And a window of walked prefixes too small to fill one UPDATE, at the size
//! of the last full one, is not started once the pump has sent an UPDATE of
//! the family's walked prefixes: it is left to the next pump.
//!
//! So later changes are never held back: each goes in the next later-change
//! turn, full or not. Nor is the last of an initial update before its
//! End-of-RIB (2), nor anything once its walk has ended. (3) keeps every
//! window that sends anything sending its oldest prefix, so a held-back
//! prefix waits only until the prefixes ahead of it have gone, in practice
//! the next pump's first UPDATE; and every pump of walked prefixes sends at
//! least one UPDATE. A prefix held back is pending, unsent, as any other:
//! the replay barrier (ADR-062) and End-of-RIB wait for it as they would.
//!
//! The windows of walked prefixes are rounded down to whole UPDATEs at the
//! size of the last full one, so with one set of attributes they pack into
//! full UPDATEs and little is built only to be held back: a window ends short
//! where the guess is wrong (the first, or where prefix lengths or attributes
//! change), or where the hold's time cuts it short. The size is a guess for
//! performance only (`FamilyQueue::prefixes_per_update`; changes have guesses
//! of their own, `changes_per_update`). Held back is built
//! twice: 1.0–1.6 % of prefixes in release dumps of 1M–3M routes.
//!
//! The walk, likewise, marks no more than its hold can then send in whole
//! UPDATEs, and waits for the next hold once that is not one more: a prefix
//! marked in one hold and sent in a later one has its Adj-RIB-Out entry out of
//! the cache by then (13 % more time building decisions at 3M routes to 8
//! peers, ADR-068).
//!
//! A full queue never ends a session. A peer that stops reading is closed by
//! the RFC 9687 `SendHoldTimer`, in the session.
//!
//! Every producer marks work or starts a walk, then pumps: the coalescing
//! flush ([`DaemonState::flush_pending`](super::DaemonState::flush_pending)
//! and `send_decisions`), the initial walk and deferral release
//! (`dump_family_v4/v6`), export policy changes, and ROUTE-REFRESH.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ironbgp_rib::{AdjRibOut, Owed, Route};
use ironbgp_session::message::{MAX_LEN, UpdateMessage};
use ironbgp_types::{Nlri, PeerType};
use tokio::sync::{Notify, mpsc, mpsc::error::TrySendError};

use super::DaemonState;
use super::mrai::{MraiInstant, MraiTracker};
use super::outbound_queue::{
    EndOfRib, FamilyQueue, HoldBudget, HoldUnit, PeerQueue, URGENT_RUN, WALK_RUN, Work, hold_now,
    hold_work,
};
use super::overlap::{Table, may_go};
use super::send_limit::SendLimit;
use super::walk::{evaluator_v4, evaluator_v6};
use crate::outbound::{
    DecisionKind, Grouping, GroupingV4, GroupingV6, OutboundDecision, PackedUpdate, PrefixDecision,
    PrefixDecisionV6, UPDATE_FIXED_OVERHEAD, UpdatePacker, eor_ipv4, eor_ipv6,
};

/// How many free slots a wait for room asks for (or half the queue, if that
/// is fewer), so that each wake-up sends a batch rather than one UPDATE.
pub(crate) const LOW_WATER: usize = 64;

/// A session whose queue filled with work still owed.
pub(crate) struct RoomRequest {
    pub(crate) peer: IpAddr,
    pub(crate) generation: u64,
    pub(crate) until: Until,
}

/// What a session's next pump waits for.
pub(crate) enum Until {
    /// Room in its queue.
    Room(mpsc::Sender<UpdateMessage>),
    /// Its `send_rate_limit` lets bulk go again (ADR-123). Holds nothing of the
    /// session, so that one that ends meanwhile is not kept from closing.
    Limit(Duration),
}

/// A wait of a session's that is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Wake {
    pub(crate) peer: IpAddr,
    pub(crate) generation: u64,
    /// It was [`Until::Limit`].
    pub(crate) paced: bool,
}

/// The longest one wait for a limit lasts. A longer one is made of several, so
/// that what a session that has ended leaves behind is gone soon.
const LONGEST_PACED_WAIT: Duration = Duration::from_secs(1);

impl RoomRequest {
    /// What [`wait`](Self::wait) resolves to.
    pub(crate) fn wake(&self) -> Wake {
        Wake {
            peer: self.peer,
            generation: self.generation,
            paced: matches!(self.until, Until::Limit(_)),
        }
    }

    /// Resolves once [`LOW_WATER`] slots, or half the queue if that is fewer,
    /// are free (at once, if they are already), or the session's queue has
    /// closed. Half, so that a pump refills the queue before it runs dry.
    /// The slots are released before it returns: they are for the pump.
    /// For a limit, once its time is over.
    pub(crate) async fn wait(self) -> Wake {
        let wake = self.wake();
        match self.until {
            Until::Room(sender) => {
                let slots = LOW_WATER.min(sender.max_capacity() / 2).max(1);
                drop(sender.reserve_many(slots).await);
            }
            Until::Limit(time) => tokio::time::sleep(time.min(LONGEST_PACED_WAIT)).await,
        }
        wake
    }
}

/// Room requests, from whichever pump found a queue full (the event loop, or a
/// management request under the state lock) to the event loop.
#[derive(Default)]
pub(crate) struct RoomRequests {
    wanted: Mutex<Vec<RoomRequest>>,
    notify: Notify,
}

impl RoomRequests {
    pub(super) fn push(&self, request: RoomRequest) {
        self.wanted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
        self.notify.notify_one();
    }

    /// Every request made since the last call.
    pub(crate) fn take(&self) -> Vec<RoomRequest> {
        std::mem::take(
            &mut *self
                .wanted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Resolves when a request may have been made. Holds one wake-up, so a
    /// request made while nothing waits is not missed.
    pub(crate) async fn requested(&self) {
        self.notify.notified().await;
    }
}

/// The UPDATE queue a configured peer has before its first session is
/// Established: closed, so nothing can be queued on it. Each Established
/// session brings its own (`DaemonState::adopt_update_queue`).
pub(crate) fn no_session_queue() -> mpsc::Sender<UpdateMessage> {
    mpsc::channel(1).0
}

/// The session's queue closed: the session is over.
struct SessionGone;

/// What one family's pump did.
#[derive(Default)]
struct Pumped {
    /// A route did not fit one UPDATE and was taken out of the Adj-RIB-Out.
    withheld: bool,
    /// UPDATEs of prefixes sent (End-of-RIB not counted).
    sent: usize,
    /// The prefixes in them.
    prefixes: usize,
    /// A withdrawal was set aside to wait (`overlap`): there may be more to
    /// send now than there was, though nothing was sent.
    set_aside: bool,
}

/// Where one pump (one hold, for one session) is with one family's walked
/// prefixes, for the flush rule (see the module documentation).
#[derive(Default, Clone, Copy)]
struct WalkPacking {
    /// An UPDATE of the family's walked prefixes has gone in this pump.
    sent: bool,
    /// The family's walked prefixes are done for this pump: what is left of
    /// the hold cannot fill an UPDATE of them.
    done: bool,
}

/// How a family's decisions are made and packed.
struct Family<D: OutboundDecision, P> {
    afi: &'static str,
    announce: fn(Route<D::Addr>) -> D,
    withdraw: fn(Nlri<D::Addr>) -> D,
    pack: P,
    end_of_rib: fn() -> UpdateMessage,
}

/// What one share of a session's queue sent.
#[derive(Default)]
struct Served {
    /// UPDATEs of prefixes.
    sent: usize,
    /// As [`Pumped::set_aside`].
    set_aside: bool,
}

/// How one turn of a pump ended.
enum Turn {
    /// Something was sent, or a walk advanced: go round again.
    More,
    /// Nothing more for now: no room, the hold's budget spent, or no work.
    Stop,
    Gone,
}

impl DaemonState {
    /// Starts the outbound state of `peer_ip`'s newly Established session,
    /// dropping any left from an earlier one.
    pub(super) fn start_peer_queue(&mut self, peer_ip: IpAddr) {
        self.outbound_generation += 1;
        let mut queue = PeerQueue::new(self.outbound_generation, Instant::now(), peer_ip);
        // ADR-062: End-of-RIB waits for `CompleteReplay` on every session
        // that starts before it, the timeout's included.
        let awaiting_replay = self.startup_gate.withholds_end_of_rib();
        queue.v4.awaiting_replay = awaiting_replay;
        queue.v6.awaiting_replay = awaiting_replay;
        if let Some(&limit) = self.rib.send_rate_limits.get(&peer_ip) {
            queue.limit = Some(SendLimit::new(limit, hold_now()));
            // There from the start, so that a rate can be taken of it.
            crate::metrics::on_send_rate_limited(peer_ip, 0);
        }
        queue.gauges.clear();
        self.outbound.insert(peer_ip, queue);
    }

    /// The controller has declared its replay complete (ADR-062): every
    /// End-of-RIB that was withheld goes once what its initial walk marked,
    /// and every change accepted before this call, has been sent; sessions
    /// established from now on are not held back.
    ///
    /// What the coalescing buffers hold is marked first, so the barrier
    /// covers it. A route held back by MRAI (RFC 4271 §9.2.1.1) needs no
    /// barrier: it is held only when the same destination was announced to
    /// the session less than an interval ago, so the peer already holds it
    /// from this session (not stale), or that announcement is itself pending
    /// before the barrier.
    pub(super) fn release_end_of_rib(&mut self) {
        debug_assert!(!self.startup_gate.withholds_end_of_rib());
        let peers: Vec<IpAddr> = self.outbound.keys().copied().collect();
        for peer in peers {
            self.mark_buffered(peer);
            if let Some(queue) = self.outbound.get_mut(&peer) {
                queue.v4.release_end_of_rib();
                queue.v6.release_end_of_rib();
            }
        }
        self.pump_all();
    }

    /// Drops the outbound state of `peer_ip`'s session, which has ended. It
    /// can hold an entry for every prefix of the table, so it is freed off
    /// the lock.
    pub(super) fn end_peer_queue(&mut self, peer_ip: IpAddr) {
        if let Some(queue) = self.outbound.remove(&peer_ip) {
            queue.gauges.clear();
            super::peering::retire_off_lock(queue);
        }
    }

    /// The outbound state of `peer_ip`'s Established session, or `None` if it
    /// has none (not Established, or its queue closed). Made on first use for
    /// a session registered without [`on_session_established`](Self::on_session_established),
    /// as some tests do.
    pub(super) fn peer_queue(&mut self, peer_ip: IpAddr) -> Option<&mut PeerQueue> {
        if !self.outbound.contains_key(&peer_ip) {
            if !self.rib.peer_types.contains_key(&peer_ip)
                || !self.update_senders.contains_key(&peer_ip)
            {
                return None;
            }
            self.start_peer_queue(peer_ip);
        }
        self.outbound.get_mut(&peer_ip).filter(|q| !q.closed)
    }

    /// Marks what `peer_ip`'s coalescing buffers hold as owed to its session.
    /// The decisions have already been applied to the peer's Adj-RIB-Out;
    /// only their prefixes and kinds matter here. All of them are one step, for
    /// the order of overlapping routes (ADR-101). Called by the pump before anything
    /// else, so the walk's cursor has not moved since they were made.
    fn mark_buffered(&mut self, peer_ip: IpAddr) {
        let decisions = self.pending_decisions.remove(&peer_ip).unwrap_or_default();
        let decisions_v6 = self
            .pending_decisions_v6
            .remove(&peer_ip)
            .unwrap_or_default();
        if decisions.is_empty() && decisions_v6.is_empty() {
            return;
        }
        let now = Instant::now();
        if self.peer_queue(peer_ip).is_none() {
            return;
        }
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return;
        };
        if let Some(adj) = self.adj_ribs_out.get(&peer_ip) {
            queue.v4.apply(adj, &self.rib.loc_rib, &decisions, now);
            settle_held(&mut queue.v4, &decisions, &self.mrai, peer_ip);
        }
        if let Some(adj) = self.adj_ribs_out_v6.get(&peer_ip) {
            queue
                .v6
                .apply(adj, &self.rib.loc_rib_v6, &decisions_v6, now);
            settle_held(&mut queue.v6, &decisions_v6, &self.mrai_v6, peer_ip);
        }
    }

    /// The last changes to `nlris`, just made and buffered, were asked for as
    /// urgent: whatever each session owes for them goes in the urgent changes'
    /// turns ([`FamilyQueue::make_urgent`]). Then pumps every session that has
    /// any: before that no session may be, or older changes would take the
    /// room these are to have.
    pub(crate) fn send_urgent(
        &mut self,
        nlris: &[Nlri<Ipv4Addr>],
        nlris_v6: &[Nlri<Ipv6Addr>],
        budget: &mut HoldBudget,
    ) {
        let mut peers: Vec<IpAddr> = self
            .outbound
            .keys()
            .chain(self.pending_decisions.keys())
            .chain(self.pending_decisions_v6.keys())
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        // In a fixed order, as `flush_pending`.
        peers.sort_unstable();
        for &peer_ip in &peers {
            self.mark_buffered(peer_ip);
            let Some(queue) = self.outbound.get_mut(&peer_ip).filter(|q| !q.closed) else {
                continue;
            };
            for &nlri in nlris {
                let held = self.mrai.is_pending(peer_ip, &nlri);
                queue.v4.make_urgent(nlri, held);
                if let Some(adj) = self.adj_ribs_out.get(&peer_ip) {
                    queue.v4.unhurry_if_settled(adj, &nlri);
                }
            }
            for &nlri in nlris_v6 {
                let held = self.mrai_v6.is_pending(peer_ip, &nlri);
                queue.v6.make_urgent(nlri, held);
                if let Some(adj) = self.adj_ribs_out_v6.get(&peer_ip) {
                    queue.v6.unhurry_if_settled(adj, &nlri);
                }
            }
        }
        self.pump_buffered(peers, budget);
    }

    /// A single change through the management API (`OriginateRoute`,
    /// `WithdrawOriginatedRoute`) to `nlris`: whatever each session still
    /// owes for them goes ahead of the later changes already pending there,
    /// such as the rest of a large batch (ADR-082). Then pumps the sessions the
    /// change was buffered for: before that none may be, or those would take the
    /// room there is (#834). Not the others, whose older work would only use up the
    /// hold's budget.
    pub(crate) fn send_single(
        &mut self,
        nlris: &[Nlri<Ipv4Addr>],
        nlris_v6: &[Nlri<Ipv6Addr>],
        budget: &mut HoldBudget,
    ) {
        let mut peers: Vec<IpAddr> = self.outbound.keys().copied().collect();
        // In a fixed order, as `flush_pending`.
        peers.sort_unstable();
        let mut concerned = Vec::new();
        for &peer_ip in &peers {
            let v4 = self.pending_decisions.get(&peer_ip);
            let v6 = self.pending_decisions_v6.get(&peer_ip);
            if v4.is_some_and(|d| !d.is_empty()) || v6.is_some_and(|d| !d.is_empty()) {
                concerned.push(peer_ip);
            }
            self.mark_buffered(peer_ip);
            let Some(queue) = self.outbound.get_mut(&peer_ip) else {
                continue;
            };
            // With a limit, what is ahead of the other later changes still waits
            // for it with them; urgent changes do not (ADR-123).
            let limited = queue.limit.is_some();
            #[cfg(test)]
            let limited =
                limited && !super::mutants::active(super::mutants::Mutant::SingleWaitsForLimit);
            for nlri in nlris {
                let held = self.mrai.is_pending(peer_ip, nlri);
                if limited {
                    queue.v4.make_urgent(*nlri, held);
                } else {
                    queue.v4.put_change_ahead(*nlri, held);
                }
                if let Some(adj) = self.adj_ribs_out.get(&peer_ip) {
                    queue.v4.unhurry_if_settled(adj, nlri);
                }
            }
            for nlri in nlris_v6 {
                let held = self.mrai_v6.is_pending(peer_ip, nlri);
                if limited {
                    queue.v6.make_urgent(*nlri, held);
                } else {
                    queue.v6.put_change_ahead(*nlri, held);
                }
                if let Some(adj) = self.adj_ribs_out_v6.get(&peer_ip) {
                    queue.v6.unhurry_if_settled(adj, nlri);
                }
            }
        }
        self.pump_buffered(concerned, budget);
    }

    /// Whether any session has work owed.
    pub(crate) fn has_outbound_work(&self) -> bool {
        self.outbound.values().any(PeerQueue::has_work)
    }

    /// Pumps every session with work owed, within one hold's budget: the
    /// heartbeat's fallback for a wake-up that never came. A session the
    /// budget does not reach is given a turn of its own.
    pub(crate) fn pump_all(&mut self) {
        let peers: Vec<IpAddr> = self
            .outbound
            .iter()
            .filter(|(_, q)| q.has_work())
            .map(|(&peer, _)| peer)
            .collect();
        let mut budget = HoldBudget::new(self.hold_limits);
        for peer in peers {
            if budget.spent() {
                self.ask_for_turn(peer, false);
            } else {
                self.pump_peer_within(peer, &mut budget);
            }
        }
    }

    /// Marks the decisions buffered for each of `peers` and pumps them within
    /// what is left of one hold's `budget` between them: an event batch's flush. A session the
    /// budget does not reach is given a turn of its own; so a flush pumps for
    /// one budget, not one per session (ADR-071). Marking is not paced: it is
    /// one entry per decision the batch made, which its events bound.
    pub(crate) fn pump_buffered(
        &mut self,
        peers: impl IntoIterator<Item = IpAddr>,
        budget: &mut HoldBudget,
    ) {
        for peer in peers {
            self.mark_buffered(peer);
            #[cfg(test)]
            let shared = !super::mutants::active(super::mutants::Mutant::FlushBudgetPerPeer);
            #[cfg(not(test))]
            let shared = true;
            if !shared {
                *budget = HoldBudget::new(self.hold_limits);
            }
            if budget.spent() {
                self.ask_for_turn(peer, false);
            } else {
                self.pump_peer_within(peer, budget);
            }
        }
    }

    /// The wait for room in `peer_ip`'s queue, made for session `generation`,
    /// is over. Ignored if that session has since ended: the session now
    /// Established has its own state and its own waits.
    pub(crate) fn on_room(&mut self, wake: Wake) {
        let peer_ip = wake.peer;
        match self.outbound.get_mut(&peer_ip) {
            Some(queue) if queue.generation == wake.generation => {
                if wake.paced {
                    queue.paced = false;
                } else {
                    queue.waiting = false;
                }
                #[cfg(test)]
                if super::mutants::active(super::mutants::Mutant::UrgentRunForgotten) {
                    queue.urgent_run = 0;
                }
                self.pump_peer(peer_ip);
            }
            _ => {}
        }
    }

    /// Publishes every session's pending counts, oldest pending age and walk
    /// progress.
    pub(crate) fn publish_outbound_metrics(&mut self) {
        let now = Instant::now();
        let tables = (self.rib.loc_rib.best_len(), self.rib.loc_rib_v6.best_len());
        for (&peer, queue) in &mut self.outbound {
            publish(peer, queue, tables, now);
            self.peer_conditions
                .waiting_since(peer, queue.hurried_since());
        }
    }

    /// Sends `peer_ip` as much of what it is owed as its queue has room for,
    /// within one hold's budget. See the module documentation.
    pub(crate) fn pump_peer(&mut self, peer_ip: IpAddr) {
        let mut budget = HoldBudget::new(self.hold_limits);
        self.pump_peer_within(peer_ip, &mut budget);
    }

    /// [`pump_peer`](Self::pump_peer), within what is left of `budget`.
    pub(crate) fn pump_peer_within(&mut self, peer_ip: IpAddr, budget: &mut HoldBudget) {
        self.mark_buffered(peer_ip);
        let Some(sender) = self.update_senders.get(&peer_ip).cloned() else {
            return;
        };
        if !self.outbound.get(&peer_ip).is_some_and(PeerQueue::has_work) {
            self.count_held_back(peer_ip, false);
            return;
        }
        // Until a full UPDATE has gone, the session's windows are sized for
        // what fits in one at the longest NLRI: never more than the truth
        // for the shortest attributes, so a window of that many is not cut
        // into a full UPDATE and an almost full one that waits.
        let max_len = self
            .negotiated_max_len
            .get(&peer_ip)
            .copied()
            .unwrap_or(MAX_LEN);
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            let room_for_nlri = max_len.saturating_sub(UPDATE_FIXED_OVERHEAD);
            for (per_update, longest_nlri) in [
                (&mut queue.v4.prefixes_per_update, 5),
                (&mut queue.v4.changes_per_update, 5),
                (&mut queue.v4.waiting_per_update, 5),
                (&mut queue.v4.urgent_per_update, 5),
                (&mut queue.v4.urgent_waiting_per_update, 5),
                (&mut queue.v6.prefixes_per_update, 17),
                (&mut queue.v6.changes_per_update, 17),
                (&mut queue.v6.waiting_per_update, 17),
                (&mut queue.v6.urgent_per_update, 17),
                (&mut queue.v6.urgent_waiting_per_update, 17),
            ] {
                if *per_update == 0 {
                    *per_update = (room_for_nlri / longest_nlri).max(1);
                }
            }
        }
        let mut room = sender.capacity();
        let mut withheld = false;
        let mut walked = false;
        let mut packing = [WalkPacking::default(); 2];
        let release_before = self.next_mrai_release();
        let gone = loop {
            match self.pump_turn(
                peer_ip,
                &sender,
                &mut room,
                budget,
                &mut withheld,
                &mut walked,
                &mut packing,
            ) {
                Turn::More => {}
                Turn::Stop => break false,
                Turn::Gone => break true,
            }
        };

        let tables = (self.rib.loc_rib.best_len(), self.rib.loc_rib_v6.best_len());
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return;
        };
        let mut held_back = false;
        if gone {
            // Its `Terminated` is on the way; the next session starts over.
            super::peering::retire_off_lock(queue.close());
        } else if queue.has_work() {
            if room > 0 && !budget.spent() && !queue.bulk_may_go() && !queue.urgent_can_go() {
                held_back = true;
                self.ask_for_limit(peer_ip);
            } else if !queue.waiting {
                if room == 0 {
                    crate::metrics::on_outbound_queue_full(peer_ip);
                }
                self.ask_for_turn(peer_ip, true);
            }
        }
        self.count_held_back(peer_ip, held_back);
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            if let Some(spare) = queue.take_spare() {
                super::peering::retire_off_lock(spare);
            }
            if let Some(spare) = queue.take_waiting_spare() {
                super::peering::retire_off_lock(spare);
            }
            if let Some(spare) = queue.take_pending_spare() {
                super::peering::retire_off_lock(spare);
            }
            publish(peer_ip, queue, tables, Instant::now());
            self.peer_conditions
                .waiting_since(peer_ip, queue.hurried_since());
        }
        #[cfg(test)]
        self.check_unsent(peer_ip);
        // A change held behind a route that was too large is due now, and a
        // walk's step (a re-evaluation, a ROUTE-REFRESH) may have held one
        // (#721 review): either may end before the loop's next wake-up.
        if withheld || walked {
            self.wake_for_earlier_release(release_before);
        }
        if withheld || walked {
            self.sync_advertised(peer_ip);
        }
    }

    /// Asks the event loop to pump `peer_ip` again once its queue has room
    /// (at once, if it has already), unless a wait is registered.
    fn ask_for_turn(&mut self, peer_ip: IpAddr, known_to_have_work: bool) {
        let (Some(queue), Some(sender)) = (
            self.outbound.get_mut(&peer_ip),
            self.update_senders.get(&peer_ip),
        ) else {
            return;
        };
        if queue.waiting || !(known_to_have_work || queue.has_work()) {
            return;
        }
        queue.waiting = true;
        self.room.push(RoomRequest {
            peer: peer_ip,
            generation: queue.generation,
            until: Until::Room(sender.clone()),
        });
    }

    /// Counts the time bulk for `peer_ip` was held back by its limit until now.
    /// It is held back from now on if `held_back`.
    fn count_held_back(&mut self, peer_ip: IpAddr, held_back: bool) {
        if let Some(queue) = self.outbound.get_mut(&peer_ip)
            && let Some(ms) = queue.held_back(held_back, hold_now())
        {
            crate::metrics::on_send_rate_limited(peer_ip, ms);
        }
    }

    /// Logs, as the initial update of `prefixes` starts, the least time a
    /// `send_rate_limit` makes it take. A router keeps the routes of an earlier
    /// session only for so long while it waits for End-of-RIB (RFC 4724 §4.2),
    /// and does not say how long: only its operator can compare the two.
    pub(super) fn log_limited_update(&self, peer: IpAddr, afi: &'static str, prefixes: usize) {
        if let Some(limit) = self.rib.send_rate_limits.get(&peer)
            && prefixes > 0
        {
            let seconds = prefixes.div_ceil(limit.get() as usize);
            tracing::info!(
                %peer,
                afi,
                prefixes,
                send_rate_limit = limit.get(),
                least_seconds = seconds,
                "initial update starts under a send_rate_limit"
            );
        }
    }

    /// Asks the event loop to pump `peer_ip` again once its limit lets bulk go,
    /// unless such a wait is registered.
    fn ask_for_limit(&mut self, peer_ip: IpAddr) {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::LimitWakeLost) {
            return;
        }
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return;
        };
        let Some(limit) = queue.limit.as_mut().filter(|_| !queue.paced) else {
            return;
        };
        let now = hold_now();
        let time = limit.next(now).saturating_duration_since(now);
        queue.paced = true;
        self.room.push(RoomRequest {
            peer: peer_ip,
            generation: queue.generation,
            until: Until::Limit(time),
        });
    }

    /// One turn of the pump: each End-of-RIB that is ready; then one share of
    /// the session's queue for urgent changes ([`pump_urgent`](Self::pump_urgent))
    /// or for the rest ([`pump_rest`](Self::pump_rest)).
    ///
    /// While both are pending, [`URGENT_RUN`] UPDATEs are urgent, then one is
    /// of the rest, counted across holds and wake-ups
    /// ([`PeerQueue::urgent_run`]). A share that can send nothing now does not
    /// keep the other waiting: each is tried at most once before the other
    /// has its turn.
    #[allow(clippy::too_many_arguments)]
    fn pump_turn(
        &mut self,
        peer_ip: IpAddr,
        sender: &mpsc::Sender<UpdateMessage>,
        room: &mut usize,
        budget: &mut HoldBudget,
        withheld: &mut bool,
        walked: &mut bool,
        packing: &mut [WalkPacking; 2],
    ) -> Turn {
        // RFC 4724 §4: an End-of-RIB whose initial update is out goes before
        // anything else (a limit of 0 sends only that).
        for v6 in [false, true] {
            match self.pump_family(peer_ip, v6, sender, room, budget, Work::Walk, 0, packing) {
                Ok(pumped) => *withheld |= pumped.withheld,
                Err(SessionGone) => return Turn::Gone,
            }
        }
        if *room == 0 || budget.spent() {
            return Turn::Stop;
        }

        self.visit_recent(peer_ip, *room, budget);
        self.visit_recent_withdrawn(peer_ip, budget);
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return Turn::Stop;
        };
        // Under a limit bulk goes one UPDATE at a time, each asked for anew.
        let limited = queue.limit.is_some();
        let bulk = queue.bulk_may_go();
        if !queue.urgent_can_go() {
            return match self.pump_rest(
                peer_ip,
                sender,
                room,
                budget,
                withheld,
                walked,
                packing,
                if limited { 1 } else { usize::MAX },
                bulk,
            ) {
                Ok((turn, sent)) => {
                    self.rest_served(peer_ip, sent);
                    turn
                }
                Err(SessionGone) => Turn::Gone,
            };
        }
        let rest = bulk
            && (queue.v4.walk.is_some()
                || queue.v6.walk.is_some()
                || [Work::Walk, Work::Later, Work::Waiting]
                    .iter()
                    .any(|&work| queue.v4.can_send(work) || queue.v6.can_send(work)));
        #[cfg(test)]
        let rest = rest && !super::mutants::active(super::mutants::Mutant::UrgentStarvesTheRest);
        let owed = rest && queue.urgent_run >= URGENT_RUN;
        let after_rest = queue.rest_tried;
        let served = if owed && !after_rest {
            // Its turn, one UPDATE: urgent changes go on after it, whatever
            // it says about the rest having more.
            match self.pump_rest(
                peer_ip, sender, room, budget, withheld, walked, packing, 1, true,
            ) {
                Ok((_, sent)) => {
                    self.rest_served(peer_ip, sent);
                    if sent == 0
                        && let Some(queue) = self.outbound.get_mut(&peer_ip)
                    {
                        queue.rest_tried = true;
                    }
                    true
                }
                Err(SessionGone) => return Turn::Gone,
            }
        } else {
            let limit = match (rest, owed) {
                (false, _) => usize::MAX,
                (true, false) => URGENT_RUN - queue.urgent_run,
                (true, true) => 1,
            };
            let served =
                match self.pump_urgent(peer_ip, sender, room, budget, withheld, packing, limit) {
                    Ok(served) => served,
                    Err(SessionGone) => return Turn::Gone,
                };
            let progress = served.sent > 0 || served.set_aside;
            if let Some(queue) = self.outbound.get_mut(&peer_ip) {
                queue.rest_tried = false;
                queue.urgent_run = if progress {
                    queue.urgent_run.saturating_add(served.sent).min(URGENT_RUN)
                } else {
                    // Nothing urgent can go now: the rest is next.
                    URGENT_RUN
                };
            }
            // Neither could send anything: this pump is done.
            progress || (rest && !after_rest)
        };
        if served && *room > 0 && !budget.spent() {
            Turn::More
        } else {
            Turn::Stop
        }
    }

    /// In a session's initial update, visits the prefixes last originated as
    /// urgent, enough of each family for the next urgent run in the `room`
    /// there is ([`FamilyQueue::visit_recent`]).
    fn visit_recent(&mut self, peer_ip: IpAddr, room: usize, budget: &mut HoldBudget) {
        let Some(&peer_type) = self.rib.peer_types.get(&peer_ip) else {
            return;
        };
        let interval = self.mrai_interval(peer_ip);
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return;
        };
        let run = room.min(URGENT_RUN);
        if !queue.v4.recent.is_empty()
            && let (Some(adj), Some(policy)) = (
                self.adj_ribs_out.get_mut(&peer_ip),
                self.export_policies.get(&peer_ip),
            )
        {
            let per_update = queue.v4.urgent_per_update.max(1);
            let want = (run.saturating_mul(per_update), per_update);
            let mut evaluate = evaluator_v4(&self.rib, policy, peer_ip, peer_type, interval);
            let mut table = Table {
                loc_rib: &self.rib.loc_rib,
                evaluate: &mut evaluate,
                mrai: &mut self.mrai,
            };
            queue
                .v4
                .visit_recent(&self.recent_urgent, adj, &mut table, want, budget);
        }
        if !queue.v6.recent.is_empty()
            && let (Some(adj), Some(policy)) = (
                self.adj_ribs_out_v6.get_mut(&peer_ip),
                self.export_policies_v6.get(&peer_ip),
            )
        {
            let per_update = queue.v6.urgent_per_update.max(1);
            let want = (run.saturating_mul(per_update), per_update);
            let mut evaluate = evaluator_v6(&self.rib, policy, peer_ip, peer_type, interval);
            let mut table = Table {
                loc_rib: &self.rib.loc_rib_v6,
                evaluate: &mut evaluate,
                mrai: &mut self.mrai_v6,
            };
            queue
                .v6
                .visit_recent(&self.recent_urgent_v6, adj, &mut table, want, budget);
        }
    }

    /// Once the prefixes last originated as urgent have been visited, those last
    /// withdrawn as urgent, for a peer that may hold them stale
    /// ([`FamilyQueue::visit_recent_withdrawn`]).
    fn visit_recent_withdrawn(&mut self, peer_ip: IpAddr, budget: &mut HoldBudget) {
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return;
        };
        if let Some(adj) = self.adj_ribs_out.get_mut(&peer_ip) {
            queue.v4.visit_recent_withdrawn::<PrefixDecision>(
                peer_ip,
                &self.recent_withdrawn,
                adj,
                &self.rib.loc_rib,
                budget,
            );
        }
        if let Some(adj) = self.adj_ribs_out_v6.get_mut(&peer_ip) {
            queue.v6.visit_recent_withdrawn::<PrefixDecisionV6>(
                peer_ip,
                &self.recent_withdrawn_v6,
                adj,
                &self.rib.loc_rib_v6,
                budget,
            );
        }
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::WithdrawnVisitedOnce)
            && let Some(queue) = self.outbound.get(&peer_ip)
        {
            if queue.v4.recent_withdrawn.is_empty() {
                self.recent_withdrawn.forget();
            }
            if queue.v6.recent_withdrawn.is_empty() {
                self.recent_withdrawn_v6.forget();
            }
        }
    }

    /// The rest was sent `sent` UPDATEs: after one, urgent changes have their
    /// run again.
    fn rest_served(&mut self, peer_ip: IpAddr, sent: usize) {
        if sent > 0
            && let Some(queue) = self.outbound.get_mut(&peer_ip)
        {
            queue.urgent_run = 0;
            queue.rest_tried = false;
        }
    }

    /// Urgent changes' share of the session's queue, up to `limit` UPDATEs:
    /// those that need not wait, and the withdrawals that wait with what they
    /// wait for (ADR-101), in turn while there are both. What an urgent
    /// withdrawal waits for goes in this share, urgent itself or not:
    /// otherwise the withdrawal would be as late as the rest.
    #[allow(clippy::too_many_arguments)]
    fn pump_urgent(
        &mut self,
        peer_ip: IpAddr,
        sender: &mpsc::Sender<UpdateMessage>,
        room: &mut usize,
        budget: &mut HoldBudget,
        withheld: &mut bool,
        packing: &mut [WalkPacking; 2],
        limit: usize,
    ) -> Result<Served, SessionGone> {
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return Ok(Served::default());
        };
        let free = queue.v4.can_send(Work::Urgent) || queue.v6.can_send(Work::Urgent);
        let waiting =
            queue.v4.can_send(Work::UrgentWaiting) || queue.v6.can_send(Work::UrgentWaiting);
        let (work, limit) = match (free, waiting) {
            (true, true) if queue.urgent_waiting_next => (Work::UrgentWaiting, 1),
            (true, true) => (Work::Urgent, 1),
            (false, true) => (Work::UrgentWaiting, limit),
            _ => (Work::Urgent, limit),
        };
        // One at a time while they take turns between them.
        let limit = if queue.v4.recent_takes_turns() || queue.v6.recent_takes_turns() {
            limit.min(1)
        } else {
            limit
        };
        let served = self.serve(
            peer_ip, sender, room, budget, withheld, packing, work, limit,
        )?;
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            queue.urgent_waiting_next = work == Work::Urgent;
        }
        Ok(served)
    }

    /// Sends up to `limit` UPDATEs of `work`, of the family whose turn it is
    /// first, then of the other.
    #[allow(clippy::too_many_arguments)]
    fn serve(
        &mut self,
        peer_ip: IpAddr,
        sender: &mpsc::Sender<UpdateMessage>,
        room: &mut usize,
        budget: &mut HoldBudget,
        withheld: &mut bool,
        packing: &mut [WalkPacking; 2],
        work: Work,
        limit: usize,
    ) -> Result<Served, SessionGone> {
        let first_v6 = self
            .outbound
            .get(&peer_ip)
            .is_some_and(|queue| queue.v6_first(work));
        let mut served = Served::default();
        let mut prefixes = 0;
        let mut last_v6 = None;
        for v6 in [first_v6, !first_v6] {
            if served.sent >= limit || *room == 0 || budget.spent() {
                break;
            }
            let left = limit - served.sent;
            let pumped =
                self.pump_family(peer_ip, v6, sender, room, budget, work, left, packing)?;
            *withheld |= pumped.withheld;
            served.set_aside |= pumped.set_aside;
            if pumped.sent > 0 {
                served.sent += pumped.sent;
                prefixes += pumped.prefixes;
                last_v6 = Some(v6);
            }
        }
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            queue.count_sent(work, prefixes);
            queue.next_first(work, last_v6);
        }
        Ok(served)
    }

    /// The share of everything that is not urgent, up to `most` UPDATEs: walk
    /// steps, to keep enough pending for the room there is, unless a
    /// later-change turn is owed; then one share for walked prefixes or for
    /// later changes. Returns how it ended, and how many UPDATEs went.
    ///
    /// Without `may_send` (a limit holds it back, ADR-123) only the walks are
    /// stepped, up to an UPDATE's worth: one that ends then has its End-of-RIB
    /// go at once.
    #[allow(clippy::too_many_arguments)]
    fn pump_rest(
        &mut self,
        peer_ip: IpAddr,
        sender: &mpsc::Sender<UpdateMessage>,
        room: &mut usize,
        budget: &mut HoldBudget,
        withheld: &mut bool,
        walked: &mut bool,
        packing: &mut [WalkPacking; 2],
        most: usize,
        may_send: bool,
    ) -> Result<(Turn, usize), SessionGone> {
        // A later-change turn that is owed during a walk (the walks have had
        // their run) goes before the walks are stepped.
        let later_owed = self.outbound.get(&peer_ip).is_some_and(|queue| {
            (queue.v4.walk.is_some() || queue.v6.walk.is_some())
                && [Work::Later, Work::Waiting]
                    .iter()
                    .any(|&work| queue.v4.has(work) || queue.v6.has(work))
                && queue.walk_run >= WALK_RUN
        });
        // Starved: a step that spends the hold leaves nothing for sending.
        #[cfg(test)]
        let starved = super::mutants::active(super::mutants::Mutant::WalkStepsStarveSending);
        #[cfg(not(test))]
        let starved = false;
        let later_owed = later_owed && !starved && may_send;
        #[cfg(test)]
        if !may_send && super::mutants::active(super::mutants::Mutant::WalkWaitsForLimit) {
            return Ok((Turn::Stop, 0));
        }

        // Keep each walk's pending prefixes up to what its next share of the
        // room can carry.
        let mut stepped_any = false;
        // One turn for both families: if each took its own, one of them would
        // have it every time, and sending never.
        let mut walk_has_last = None;
        for v6 in [false, true] {
            if later_owed {
                break;
            }
            let Some(queue) = self.outbound.get(&peer_ip) else {
                return Ok((Turn::Stop, 0));
            };
            let (walking, pending, per_update, fills) = if v6 {
                let f = &queue.v6;
                let fills = f.walk_feeds_window();
                (
                    f.walk.is_some(),
                    f.walked.offered(),
                    f.prefixes_per_update,
                    fills,
                )
            } else {
                let f = &queue.v4;
                let fills = f.walk_feeds_window();
                (
                    f.walk.is_some(),
                    f.walked.offered(),
                    f.prefixes_per_update,
                    fills,
                )
            };
            // One share's worth: the walk's next turn, not the whole room,
            // so that a hold spends its budget sending as well as walking,
            // and later changes get their turn in it.
            let mut want = (*room)
                .min(WALK_RUN)
                .min(most)
                .saturating_mul(per_update)
                .max(1);
            // Under the flush rule, no more than this hold can send in whole
            // UPDATEs: `s` sent after `s - pending` visited fits the hold's
            // `left` units when `s <= (left + pending) / 2`. What is marked
            // past that waits for the next hold, its Adj-RIB-Out entries no
            // longer in the cache, and every decision built from a cold entry
            // costs more: measured at 3M routes to 8 peers, 13 % more time
            // building decisions (ADR-068).
            #[cfg(test)]
            let fills =
                fills && !super::mutants::active(super::mutants::Mutant::WalkPastWholeUpdates);
            if fills && per_update > 0 && !flush_every_update() {
                let whole = (budget.left().saturating_add(pending) / 2) / per_update * per_update;
                if whole > pending {
                    want = want.min(whole);
                } else if packing[usize::from(v6)].sent {
                    // This hold cannot send another whole UPDATE after
                    // walking, and has sent one: the walk waits for the next.
                    // (Before it has sent one the walk steps as usual, so a
                    // hold always makes progress, whatever the UPDATE size.)
                    want = 0;
                }
            }
            if !walking || pending >= want || packing[usize::from(v6)].done {
                continue;
            }
            // With anything pending to send, the step gets half of what is
            // left of the hold, so that this turn still sends: a step that
            // visits only prefixes it need not send would otherwise spend
            // every hold until the walk ends, and what is pending would wait.
            // (Not walked prefixes the flush rule has done with for this
            // pump: they wait for the next.)
            let sendable = self.outbound.get(&peer_ip).is_some_and(|q| {
                (q.v4.has(Work::Walk) && !packing[0].done)
                    || (q.v6.has(Work::Walk) && !packing[1].done)
                    || [
                        Work::Later,
                        Work::Waiting,
                        Work::Urgent,
                        Work::UrgentWaiting,
                    ]
                    .iter()
                    .any(|&work| q.v4.has(work) || q.v6.has(work))
            });
            let mut part = if sendable && !starved {
                let odd = budget.left() == 1
                    && *walk_has_last.get_or_insert_with(|| {
                        self.outbound
                            .get_mut(&peer_ip)
                            .is_some_and(PeerQueue::take_last)
                    });
                Some(budget.half(odd))
            } else {
                None
            };
            let taken = part.as_ref().map_or(0, HoldBudget::left);
            let step_budget = part.as_mut().unwrap_or(budget);
            let stepped = if v6 {
                self.walk_step_v6(peer_ip, want, step_budget)
            } else {
                self.walk_step_v4(peer_ip, want, step_budget)
            };
            if let Some(part) = &part {
                budget.absorb(part, taken);
            }
            *walked |= stepped.visited > 0;
            stepped_any |= stepped.visited > 0;
            if stepped.finished {
                // Its End-of-RIB, if it was the initial walk, goes first.
                return Ok((Turn::More, 0));
            }
            if budget.spent() {
                return Ok((Turn::Stop, 0));
            }
        }

        if !may_send {
            let turn = if stepped_any { Turn::More } else { Turn::Stop };
            return Ok((turn, 0));
        }
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return Ok((Turn::Stop, 0));
        };
        // What can be sent now, not what is pending: walked prefixes that
        // must wait for End-of-RIB are not walk work yet. Choosing walk work
        // for them would send nothing, and the turn would end with the later
        // changes End-of-RIB waits for still unsent, every turn (ADR-062).
        // Walked prefixes the flush rule is done with for this pump are not
        // walk work now, so later changes are not kept waiting behind them.
        let walk = (queue.v4.can_send(Work::Walk) && !packing[0].done)
            || (queue.v6.can_send(Work::Walk) && !packing[1].done);
        let later = queue.v4.can_send(Work::Later) || queue.v6.can_send(Work::Later);
        // Withdrawals that wait (ADR-101) share the later changes' turns, one
        // UPDATE each.
        let waiting = queue.v4.can_send(Work::Waiting) || queue.v6.can_send(Work::Waiting);
        let (other, share) = match (later, waiting) {
            (true, true) if queue.waiting_next => (Work::Waiting, 1),
            (true, true) => (Work::Later, 1),
            (false, true) => (Work::Waiting, usize::MAX),
            _ => (Work::Later, usize::MAX),
        };
        let later = later || waiting;
        if !later {
            queue.walk_run = WALK_RUN;
        }
        let (work, limit) = match (walk, later) {
            (false, false) => {
                // A walk that has just marked nothing it can send yet goes
                // round again; one that has visited the whole table has
                // ended, and one not stepped this turn waits for the next
                // pump.
                let walking = queue.v4.walk.is_some() || queue.v6.walk.is_some();
                let turn = if walking && stepped_any {
                    Turn::More
                } else {
                    Turn::Stop
                };
                return Ok((turn, 0));
            }
            (true, false) => (Work::Walk, usize::MAX),
            // An owed turn, taken before the walks were stepped: one
            // UPDATE, as below, so that the families keep taking turns.
            (false, true) if later_owed => (other, 1),
            (false, true) => (other, share),
            (true, true) if queue.walk_run < WALK_RUN => (Work::Walk, WALK_RUN - queue.walk_run),
            (true, true) => (other, 1),
        };
        let done_before = packing.map(|p| p.done);
        let Served { sent, set_aside } = self.serve(
            peer_ip,
            sender,
            room,
            budget,
            withheld,
            packing,
            work,
            limit.min(most),
        )?;
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            if work == Work::Walk {
                queue.walk_run = queue.walk_run.saturating_add(sent);
            } else {
                queue.waiting_next = work == Work::Later;
                // A turn that only set withdrawals aside has not used the
                // later changes' share.
                if sent > 0 || !set_aside {
                    queue.walk_run = 0;
                }
            }
        }
        // A family the flush rule has just done with goes round once more,
        // so that later changes still get this pump.
        let newly_done = packing.map(|p| p.done) != done_before;
        let turn = if sent == 0 && !newly_done && !set_aside {
            Turn::Stop
        } else {
            Turn::More
        };
        Ok((turn, sent))
    }

    /// Sends up to `limit` UPDATEs of one family's `work` (see
    /// [`pump_family`]).
    #[allow(clippy::too_many_arguments)]
    fn pump_family(
        &mut self,
        peer_ip: IpAddr,
        v6: bool,
        sender: &mpsc::Sender<UpdateMessage>,
        room: &mut usize,
        budget: &mut HoldBudget,
        work: Work,
        limit: usize,
        packing: &mut [WalkPacking; 2],
    ) -> Result<Pumped, SessionGone> {
        let peer_type = self
            .rib
            .peer_types
            .get(&peer_ip)
            .copied()
            .unwrap_or(PeerType::External);
        let max_len = self
            .negotiated_max_len
            .get(&peer_ip)
            .copied()
            .unwrap_or(MAX_LEN);
        let four_byte = self.four_byte_peers.contains(&peer_ip);
        let interval = self.mrai_interval(peer_ip);
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return Ok(Pumped::default());
        };
        let established_at = queue.established_at;
        let packing = &mut packing[usize::from(v6)];
        if v6 {
            let (Some(adj), Some(policy)) = (
                self.adj_ribs_out_v6.get_mut(&peer_ip),
                self.export_policies_v6.get(&peer_ip),
            ) else {
                return Ok(Pumped::default());
            };
            let mut evaluate = evaluator_v6(&self.rib, policy, peer_ip, peer_type, interval);
            let mut table = Table {
                loc_rib: &self.rib.loc_rib_v6,
                evaluate: &mut evaluate,
                mrai: &mut self.mrai_v6,
            };
            let family = Family::<PrefixDecisionV6, _> {
                afi: "ipv6",
                announce: PrefixDecisionV6::Announce,
                withdraw: PrefixDecisionV6::Withdraw,
                pack: || GroupingV6::new(peer_ip, max_len, peer_type, four_byte),
                end_of_rib: eor_ipv6,
            };
            pump_family(
                peer_ip,
                interval,
                &family,
                &mut queue.v6,
                adj,
                &mut table,
                sender,
                room,
                budget,
                established_at,
                work,
                limit,
                packing,
            )
        } else {
            let (Some(adj), Some(policy)) = (
                self.adj_ribs_out.get_mut(&peer_ip),
                self.export_policies.get(&peer_ip),
            ) else {
                return Ok(Pumped::default());
            };
            let mut evaluate = evaluator_v4(&self.rib, policy, peer_ip, peer_type, interval);
            let mut table = Table {
                loc_rib: &self.rib.loc_rib,
                evaluate: &mut evaluate,
                mrai: &mut self.mrai,
            };
            let family = Family::<PrefixDecision, _> {
                afi: "ipv4",
                announce: PrefixDecision::Announce,
                withdraw: PrefixDecision::Withdraw,
                pack: || GroupingV4::new(peer_ip, max_len, peer_type, four_byte),
                end_of_rib: eor_ipv4,
            };
            pump_family(
                peer_ip,
                interval,
                &family,
                &mut queue.v4,
                adj,
                &mut table,
                sender,
                room,
                budget,
                established_at,
                work,
                limit,
                packing,
            )
        }
    }
}

/// Forgets the single and urgent changes that MRAI held back and that came to nothing:
/// of the `decisions` just applied, those that change nothing for a prefix no
/// longer held, as the peer has the route already.
fn settle_held<D: OutboundDecision>(
    queue: &mut FamilyQueue<D::Addr>,
    decisions: &[D],
    mrai: &MraiTracker<D::Addr>,
    peer_ip: IpAddr,
) {
    if !queue.holds_hurried() {
        return;
    }
    for decision in decisions {
        let nlri = decision.prefix().masked();
        if decision.kind() == DecisionKind::NoChange && !mrai.is_pending(peer_ip, &nlri) {
            queue.hold_came_to_nothing(nlri);
        }
    }
}

/// Sends up to `limit` UPDATEs of one family's `work`, while there is `room`
/// and `budget`, building them from the Adj-RIB-Out at that moment. Before
/// each, if the family's initial update is out, its End-of-RIB (not counted
/// in `limit`, nor in `budget`): RFC 4724 §4, "The End-of-RIB marker MUST be
/// sent ... once it completes the initial routing update". So it follows the
/// last UPDATE of the initial walk at once, ahead of the family's later
/// changes.
///
/// Each decision is built and grouped in one paced step, so a reading of the
/// clock covers both (ADR-068); the UPDATEs are then taken one at a time.
/// Walked prefixes follow the flush rule (module documentation).
#[allow(clippy::too_many_arguments)]
fn pump_family<D, G, Gr, P>(
    peer_ip: IpAddr,
    interval: Duration,
    family: &Family<D, P>,
    queue: &mut FamilyQueue<D::Addr>,
    adj: &mut AdjRibOut<D::Addr>,
    table: &mut Table<'_, D::Addr>,
    sender: &mpsc::Sender<UpdateMessage>,
    room: &mut usize,
    budget: &mut HoldBudget,
    established_at: Instant,
    work: Work,
    limit: usize,
    packing: &mut WalkPacking,
) -> Result<Pumped, SessionGone>
where
    D: OutboundDecision,
    Gr: Grouping<Decision = D, Group = G>,
    P: Fn() -> Gr,
    UpdatePacker<D, G>: Iterator<Item = PackedUpdate<D::Addr>>,
{
    let mut pumped = Pumped::default();
    // The most prefixes a full UPDATE carried: the next windows' unit; and
    // every prefix sent, for the density when none was full.
    let mut most_full = 0_usize;
    let mut prefixes = 0_usize;
    // And every decision built, sent or not.
    let mut decided = 0_usize;
    // Enough prefixes to fill what may be sent at the last pump's packing
    // density, doubled each time a window leaves room: the prefixes left
    // unsent in a window are at most what was sent, so the work stays
    // proportional to what goes out. Never more than the hold has left.
    let mut window = limit
        .min(*room)
        .saturating_mul(*queue.per_update(work))
        .max(1);
    while *room > 0 {
        // RFC 4724 §2, §4: once, as soon as the initial update is out.
        if queue.end_of_rib_ready() {
            match sender.try_send((family.end_of_rib)()) {
                Ok(()) => {
                    *room -= 1;
                    queue.end_of_rib = EndOfRib::Sent;
                    // The peer holds nothing stale any more (#703).
                    super::stale_window::close(peer_ip, adj);
                    queue.recent_withdrawn = 0..0;
                    crate::metrics::on_initial_export_complete(
                        peer_ip,
                        family.afi,
                        established_at.elapsed(),
                    );
                }
                Err(TrySendError::Full(_)) => *room = 0,
                Err(TrySendError::Closed(_)) => return Err(SessionGone),
            }
            continue;
        }
        if pumped.sent >= limit || budget.spent() {
            break;
        }
        // The flush rule applies to walked prefixes while what the walk marks
        // next can join them; never to later changes.
        let fill = work == Work::Walk && queue.walk_feeds_window() && !flush_every_update();
        if fill && packing.done {
            break;
        }
        let mut n = window.min(budget.left()).max(1);
        if fill {
            // Whole UPDATEs' worth, at the last full UPDATE's size. Less
            // than one, of what the hold can take or of what is pending, is
            // left to the next pump, once this one has sent an UPDATE of
            // walked prefixes (so every pump sends one).
            let unit = queue.prefixes_per_update;
            if packing.sent && n.min(queue.walked.offered()) < unit {
                packing.done = true;
                break;
            }
            if n >= unit {
                n -= n % unit;
            }
        }
        // Read one pending prefix at a time inside the paced loop below: each
        // is a lookup in a table-sized set, a cache miss at 1M prefixes, so a
        // window read whole before the first clock reading ran unpaced
        // (ADR-068).
        let passes = queue.passes();
        // Not from the front of a set: a turn of the withdrawals that wait, or,
        // with no walked prefix to send, what End-of-RIB waits for (`overlap`).
        let urgent = work == Work::UrgentWaiting;
        let turn = work
            .is_waiting()
            .then(|| queue.waiting_turn(urgent, adj, table, n, budget));
        let served: Vec<_> = match &turn {
            Some(turn) => turn.prefixes.clone(),
            None if work == Work::Walk && queue.pending_of(work).next().is_none() => {
                let mut needed = Vec::new();
                for nlri in queue.end_of_rib_needs().take(n) {
                    needed.push(nlri);
                    if budget.pace(1) {
                        break;
                    }
                }
                needed
            }
            // Nor urgent changes, which may be in either set.
            None if work == Work::Urgent => {
                let mut first = Vec::new();
                for nlri in queue.urgent_now().take(n) {
                    first.push(nlri);
                    if budget.pace(1) {
                        break;
                    }
                }
                first
            }
            None => Vec::new(),
        };
        let served: Vec<_> = served
            .into_iter()
            .filter_map(|nlri| queue.pending_entry(&nlri).map(|(_, entry)| (nlri, entry)))
            .collect();
        let (set, horizon, mut unsent) = queue.source(work);
        let offered = set
            .offered_before(horizon)
            .take(if turn.is_some() || work == Work::Urgent {
                0
            } else {
                n
            });
        let mut batch = offered.chain(served).peekable();
        if batch.peek().is_none() {
            break;
        }
        #[cfg(test)]
        let timed = !super::mutants::active(super::mutants::Mutant::DecisionsUntimed);
        #[cfg(not(test))]
        let timed = true;
        #[cfg(test)]
        let unpaced = super::mutants::active(super::mutants::Mutant::GroupingUnpaced);
        #[cfg(not(test))]
        let unpaced = false;
        let mut grouping = (family.pack)();
        let mut ungrouped = Vec::new();
        // The oldest pending prefix of the window with something to send:
        // the flush rule never holds it back.
        let mut oldest = None;
        let mut built = 0_usize;
        let mut never_held = Vec::new();
        let mut set_aside = Vec::new();
        for (nlri, entry) in batch {
            // Building a decision (a lookup in a table-sized Adj-RIB-Out and
            // a route copy) and grouping it (encoding its attributes) is
            // most of an UPDATE's cost, so each is one unit of the hold's
            // work: what is left of the window stays pending for the next
            // hold.
            if timed && built > 0 && budget.pace(1) {
                break;
            }
            // What the peer is owed: the Adj-RIB-Out's route, if the peer
            // has not been sent it; else a withdrawal, if the peer holds a
            // route; else nothing. A prefix changed back to what the peer
            // holds, or announced and withdrawn unsent, owes nothing (RFC 4271
            // §9.2; `AdjRibOut`'s "what the peer holds").
            let decision = match owed(adj, &nlri, entry.was_advertised) {
                Owed::Announce(route) => (family.announce)(route),
                // Rule 1 (ADR-101): not before what overlaps it and is as
                // old. In a turn of those that wait, this has been asked.
                Owed::Withdraw
                    if !work.is_waiting() && !may_go(unsent.index(), &passes, nlri, entry.time) =>
                {
                    set_aside.push(nlri);
                    budget.spend(1);
                    continue;
                }
                Owed::Withdraw => (family.withdraw)(nlri),
                Owed::Nothing => {
                    never_held.push(nlri);
                    budget.spend(1);
                    continue;
                }
            };
            hold_work(HoldUnit::Decided, 1);
            oldest.get_or_insert(nlri);
            built += 1;
            if unpaced {
                ungrouped.push(decision);
            } else {
                hold_work(HoldUnit::Grouped, 1);
                grouping.push(decision);
            }
        }
        for nlri in &never_held {
            queue.remove(nlri);
        }
        for nlri in set_aside {
            queue.wait(nlri);
            pumped.set_aside = true;
        }
        for decision in ungrouped {
            hold_work(HoldUnit::Grouped, 1);
            grouping.push(decision);
        }
        decided += built;
        let mut held_back = false;
        if built > 0 {
            let mut packer = grouping.finish();
            while let Some(PackedUpdate {
                message,
                prefixes: carried,
                open,
            }) = packer.next()
            {
                // The flush rule: the window's last UPDATE, with room for
                // more, waits at the front of `walked` for the prefixes the
                // walk marks next, unless it carries the oldest. An earlier
                // UPDATE carried that, so this window has sent one; the turn
                // ends, and the next steps the walk before it packs again.
                if fill
                    && open
                    && packer.is_done()
                    && oldest.is_some_and(|oldest| !carried.contains(&oldest))
                {
                    #[cfg(test)]
                    if super::mutants::active(super::mutants::Mutant::HeldBackLost) {
                        for nlri in &carried {
                            queue.remove(nlri);
                            queue.unsent.sent(*nlri);
                        }
                    }
                    #[cfg(test)]
                    super::outbound_queue::hold_trace::held_back(carried.len());
                    held_back = true;
                    break;
                }
                // RFC 4724 §4: End-of-RIB, once ready, is the next UPDATE. An
                // UPDATE of this window can have made it so, if the window is
                // not the walk's own but had the last of the initial update
                // in it (an urgent change, or what a withdrawal waited for).
                // The loop above sends it; what is left here is built again.
                if queue.end_of_rib_ready() && !overtakes_end_of_rib() {
                    break;
                }
                #[cfg(test)]
                if queue.end_of_rib_ready() {
                    queue.end_of_rib_overtaken = true;
                }
                hold_work(HoldUnit::Sent, 1);
                match sender.try_send(message) {
                    Ok(()) => {
                        // RFC 4271 §9.2.1.1 measures from the UPDATE sent:
                        // an announcement's interval starts here, where it is
                        // handed to the session, on every path (#180).
                        let now = MraiInstant::now();
                        if work == Work::Urgent {
                            queue.urgent_sent(&carried);
                        }
                        for nlri in &carried {
                            queue.remove(nlri);
                            queue.unsent.sent(*nlri);
                            adj.sent(nlri);
                            if adj.contains(nlri) {
                                table.mrai.sent(peer_ip, interval, *nlri, now);
                            }
                        }
                        *room -= 1;
                        pumped.sent += 1;
                        if let Some(turn) = &turn {
                            queue.waiting_served(urgent, turn);
                        }
                        prefixes += carried.len();
                        pumped.prefixes += carried.len();
                        if !open {
                            most_full = most_full.max(carried.len());
                        }
                        if work == Work::Walk {
                            packing.sent = true;
                        }
                        budget.spend(carried.len());
                        crate::metrics::on_update_sent(peer_ip);
                    }
                    // Room was taken since it was counted (a wait for room
                    // holds slots while it gathers them).
                    Err(TrySendError::Full(_)) => *room = 0,
                    Err(TrySendError::Closed(_)) => return Err(SessionGone),
                }
                if *room == 0 || pumped.sent >= limit || budget.spent() {
                    break;
                }
            }
            // RFC 4271 §9.2, RFC 8654 §4: a route too large for one UPDATE is
            // not advertised. Out of the Adj-RIB-Out, so the prefix is
            // withdrawn if the peer holds it, like any other (ADR-101), or
            // dropped.
            // A later version held back by `advertisement_interval` has no
            // earlier UPDATE to keep its distance from (§9.2.1.1), so its hold
            // ends here.
            for nlri in packer.into_withheld().0 {
                adj.withdraw(&nlri);
                queue.too_large(adj, table.loc_rib, nlri);
                #[cfg(test)]
                let keep = super::mutants::active(super::mutants::Mutant::MraiHoldOutlivesWithheld);
                #[cfg(not(test))]
                let keep = false;
                if !keep {
                    table.mrai.end_hold(peer_ip, &nlri, MraiInstant::now());
                }
                pumped.withheld = true;
            }
        }
        if held_back {
            break;
        }
        window = window.saturating_mul(2);
    }
    queue.learn_packing(work, most_full, prefixes, pumped.sent, decided > prefixes);
    Ok(pumped)
}

/// What the peer is owed for `nlri` ([`AdjRibOut::owed`]). Under
/// `Mutant::OwedIgnoresPeer` (test builds only), as before it was known what
/// the peer holds: the Adj-RIB-Out's route whether the peer holds it or not,
/// else a withdrawal if the peer held the prefix when it was marked
/// (`was_advertised`, `true` when unknown).
fn owed<A: ironbgp_types::IpAddress>(
    adj: &AdjRibOut<A>,
    nlri: &Nlri<A>,
    was_advertised: bool,
) -> Owed<A> {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::OwedIgnoresPeer) {
        return match adj.get(nlri) {
            Some(route) => Owed::Announce(route),
            None if was_advertised => Owed::Withdraw,
            None => Owed::Nothing,
        };
    }
    #[cfg(not(test))]
    let _ = was_advertised;
    adj.owed(nlri)
}

/// `Mutant::UrgentOvertakesEndOfRib` (test builds only): a window is sent to
/// its end, though an UPDATE of it was the last that End-of-RIB waited for.
/// So it is under `Mutant::AnnounceWithdrawsFirst`, which puts a prefix in two
/// UPDATEs of a window: with the first sent, the prefix is no longer pending,
/// so a window cut short there would lose the second.
fn overtakes_end_of_rib() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::UrgentOvertakesEndOfRib)
        || super::mutants::active(super::mutants::Mutant::AnnounceWithdrawsFirst);
    #[cfg(not(test))]
    false
}

/// `Mutant::OpenUpdatesFlushed` (test builds only): no flush rule.
fn flush_every_update() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::OpenUpdatesFlushed);
    #[cfg(not(test))]
    false
}

/// Publishes `queue`'s pending counts, oldest pending age and walk progress.
/// `tables` is the size of each family's Loc-RIB, from which what a walk has
/// left is estimated.
#[cfg_attr(not(test), allow(unused_variables))]
fn publish(peer: IpAddr, queue: &mut PeerQueue, tables: (usize, usize), now: Instant) {
    let age = |at: Option<Instant>| at.map_or(0.0, |at| now.duration_since(at).as_secs_f64());
    let oldest = |a: Option<Instant>, b: Option<Instant>| match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let v4_age = age(oldest(
        queue.v4.walked.oldest_marked_at(),
        queue.v4.changes.oldest_marked_at(),
    ));
    let v6_age = age(oldest(
        queue.v6.walked.oldest_marked_at(),
        queue.v6.changes.oldest_marked_at(),
    ));
    let (v4_walked, v4_left) = progress(queue.v4.walk, tables.0);
    let (v6_walked, v6_left) = progress(queue.v6.walk, tables.1);
    #[cfg(test)]
    published::note();
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::OutboundGaugesByName) {
        crate::metrics::set_outbound_pending(peer, "ipv4", queue.v4.pending(), v4_age);
        crate::metrics::set_outbound_pending(peer, "ipv6", queue.v6.pending(), v6_age);
        crate::metrics::set_outbound_walk(peer, "ipv4", v4_walked, v4_left);
        crate::metrics::set_outbound_walk(peer, "ipv6", v6_walked, v6_left);
        return;
    }
    let gauges = &queue.gauges;
    gauges.set_pending(false, queue.v4.pending(), v4_age);
    gauges.set_pending(true, queue.v6.pending(), v6_age);
    gauges.set_walk(false, v4_walked, v4_left);
    gauges.set_walk(true, v6_walked, v6_left);
}

/// Prefixes a walk has visited and, estimated from the size of the table
/// now, has left (both 0 with no walk).
fn progress<A: ironbgp_types::IpAddress>(
    walk: Option<super::outbound_queue::TableWalk<A>>,
    table: usize,
) -> (usize, usize) {
    walk.map_or((0, 0), |w| (w.walked, table.saturating_sub(w.walked)))
}

/// How many times [`publish`] ran on this thread, for the counted-cost test
/// of the outbound gauges.
#[cfg(test)]
pub(super) mod published {
    thread_local! {
        static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn note() {
        COUNT.with(|c| c.set(c.get() + 1));
    }

    /// The count since the last call.
    pub(crate) fn take() -> usize {
        COUNT.with(|c| c.replace(0))
    }
}
