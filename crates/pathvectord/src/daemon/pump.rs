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
//! - walked prefixes and later changes take turns: every [`WALK_RUN`] UPDATEs
//!   of walked prefixes, of either family, are followed by one of later
//!   changes, so neither waits for the other to run out. Each End-of-RIB goes
//!   the moment the last prefix of its initial walk is accepted, before
//!   anything else. Within each kind of turn the families take turns
//!   ([`PeerQueue::next_first`]);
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
//! A full queue never ends a session. A peer that stops reading is closed by
//! the RFC 9687 `SendHoldTimer`, in the session.
//!
//! Every producer marks work or starts a walk, then pumps: the coalescing
//! flush ([`DaemonState::flush_pending`](super::DaemonState::flush_pending)
//! and `send_decisions`), the initial walk and deferral release
//! (`dump_family_v4/v6`), export policy changes, and ROUTE-REFRESH.

use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

use pathvector_rib::{AdjRibOut, Route};
use pathvector_session::message::{MAX_LEN, UpdateMessage};
use pathvector_types::{Nlri, PeerType};
use tokio::sync::{Notify, mpsc, mpsc::error::TrySendError};

use super::DaemonState;
use super::outbound_queue::{EndOfRib, FamilyQueue, HoldBudget, PeerQueue, WALK_RUN, Work};
use crate::outbound::{
    OutboundDecision, PackedUpdate, PrefixDecision, PrefixDecisionV6, UpdatePacker, UpdatePackerV4,
    UpdatePackerV6, eor_ipv4, eor_ipv6,
};

/// How many free slots a wait for room asks for (or half the queue, if that
/// is fewer), so that each wake-up sends a batch rather than one UPDATE.
pub(crate) const LOW_WATER: usize = 64;

/// A session whose queue filled with work still owed.
pub(crate) struct RoomRequest {
    pub(crate) peer: IpAddr,
    pub(crate) generation: u64,
    pub(crate) sender: mpsc::Sender<UpdateMessage>,
}

impl RoomRequest {
    /// Resolves once [`LOW_WATER`] slots, or half the queue if that is fewer,
    /// are free (at once, if they are already), or the session's queue has
    /// closed. Half, so that a pump refills the queue before it runs dry.
    /// The slots are released before it returns: they are for the pump.
    pub(crate) async fn wait(self) -> (IpAddr, u64) {
        let slots = LOW_WATER.min(self.sender.max_capacity() / 2).max(1);
        drop(self.sender.reserve_many(slots).await);
        (self.peer, self.generation)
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
    fn push(&self, request: RoomRequest) {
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
}

/// How a family's decisions are made and packed.
struct Family<D: OutboundDecision, P> {
    afi: &'static str,
    announce: fn(Route<D::Addr>) -> D,
    withdraw: fn(Nlri<D::Addr>) -> D,
    pack: P,
    end_of_rib: fn() -> UpdateMessage,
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
        let mut queue = PeerQueue::new(self.outbound_generation, Instant::now());
        // ADR-062: End-of-RIB waits for `CompleteReplay` on every session
        // that starts before it, the timeout's included.
        let awaiting_replay = self.startup_gate.withholds_end_of_rib();
        queue.v4.awaiting_replay = awaiting_replay;
        queue.v6.awaiting_replay = awaiting_replay;
        self.outbound.insert(peer_ip, queue);
        crate::metrics::clear_outbound(peer_ip);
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

    /// Drops the outbound state of `peer_ip`'s session, which has ended.
    pub(super) fn end_peer_queue(&mut self, peer_ip: IpAddr) {
        if self.outbound.remove(&peer_ip).is_some() {
            crate::metrics::clear_outbound(peer_ip);
        }
    }

    /// The outbound state of `peer_ip`'s Established session, or `None` if it
    /// has none (not Established, or its queue closed). Made on first use for
    /// a session registered without [`on_established`](Self::on_established),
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
    /// only their prefixes matter here. Called by the pump before anything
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
        let Some(queue) = self.peer_queue(peer_ip) else {
            return;
        };
        queue.v4.changes.begin_batch(now);
        for nlri in decisions.iter().filter_map(OutboundDecision::nlri) {
            queue.v4.mark_change(nlri);
        }
        queue.v6.changes.begin_batch(now);
        for nlri in decisions_v6.iter().filter_map(OutboundDecision::nlri) {
            queue.v6.mark_change(nlri);
        }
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

    /// The wait for room in `peer_ip`'s queue, made for session `generation`,
    /// is over. Ignored if that session has since ended: the session now
    /// Established has its own state and its own waits.
    pub(crate) fn on_room(&mut self, peer_ip: IpAddr, generation: u64) {
        match self.outbound.get_mut(&peer_ip) {
            Some(queue) if queue.generation == generation => {
                queue.waiting = false;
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
            return;
        }
        let mut room = sender.capacity();
        let mut withheld = false;
        let mut walked = false;
        let gone = loop {
            match self.pump_turn(
                peer_ip,
                &sender,
                &mut room,
                budget,
                &mut withheld,
                &mut walked,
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
        if gone {
            // Its `Terminated` is on the way; the next session starts over.
            queue.close();
        } else if queue.has_work() && !queue.waiting {
            if room == 0 {
                crate::metrics::on_outbound_queue_full(peer_ip);
            }
            self.ask_for_turn(peer_ip, true);
        }
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            publish(peer_ip, queue, tables, Instant::now());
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
            sender: sender.clone(),
        });
    }

    /// One turn of the pump: each End-of-RIB that is ready; walk steps, to
    /// keep enough pending for the room there is, unless a later-change turn
    /// is owed; then one share of the session's queue for walked prefixes or
    /// for later changes.
    #[allow(clippy::too_many_arguments)]
    fn pump_turn(
        &mut self,
        peer_ip: IpAddr,
        sender: &mpsc::Sender<UpdateMessage>,
        room: &mut usize,
        budget: &mut HoldBudget,
        withheld: &mut bool,
        walked: &mut bool,
    ) -> Turn {
        // RFC 4724 §4: an End-of-RIB whose initial update is out goes before
        // anything else (a limit of 0 sends only that).
        for v6 in [false, true] {
            match self.pump_family(peer_ip, v6, sender, room, budget, Work::Walk, 0) {
                Ok(pumped) => *withheld |= pumped.withheld,
                Err(SessionGone) => return Turn::Gone,
            }
        }
        if *room == 0 || budget.spent() {
            return Turn::Stop;
        }

        // A later-change turn that is owed during a walk (the walks have had
        // their run) goes before the walks are stepped.
        let later_owed = self.outbound.get(&peer_ip).is_some_and(|queue| {
            (queue.v4.walk.is_some() || queue.v6.walk.is_some())
                && (queue.v4.has(Work::Later) || queue.v6.has(Work::Later))
                && queue.walk_run >= WALK_RUN
        });
        // Starved: a step that spends the hold leaves nothing for sending.
        #[cfg(test)]
        let starved = super::mutants::active(super::mutants::Mutant::WalkStepsStarveSending);
        #[cfg(not(test))]
        let starved = false;
        let later_owed = later_owed && !starved;

        // Keep each walk's pending prefixes up to what its next share of the
        // room can carry.
        for v6 in [false, true] {
            if later_owed {
                break;
            }
            let Some(queue) = self.outbound.get(&peer_ip) else {
                return Turn::Stop;
            };
            let (walking, pending, per_update) = if v6 {
                let f = &queue.v6;
                (f.walk.is_some(), f.walked.len(), f.prefixes_per_update)
            } else {
                let f = &queue.v4;
                (f.walk.is_some(), f.walked.len(), f.prefixes_per_update)
            };
            // One share's worth: the walk's next turn, not the whole room,
            // so that a hold spends its budget sending as well as walking,
            // and later changes get their turn in it.
            let want = (*room).min(WALK_RUN).saturating_mul(per_update).max(1);
            if !walking || pending >= want {
                continue;
            }
            // With anything pending to send, the step gets half of what is
            // left of the hold, so that this turn still sends: a step that
            // visits only prefixes it need not send would otherwise spend
            // every hold until the walk ends, and what is pending would wait.
            let sendable = self.outbound.get(&peer_ip).is_some_and(|q| {
                q.v4.has(Work::Walk)
                    || q.v6.has(Work::Walk)
                    || q.v4.has(Work::Later)
                    || q.v6.has(Work::Later)
            });
            let mut part = if sendable && !starved {
                Some(budget.half())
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
            if stepped.finished {
                // Its End-of-RIB, if it was the initial walk, goes first.
                return Turn::More;
            }
            if budget.spent() {
                return Turn::Stop;
            }
        }

        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return Turn::Stop;
        };
        // What can be sent now, not what is pending: walked prefixes that
        // must wait for End-of-RIB are not walk work yet. Choosing walk work
        // for them would send nothing, and the turn would end with the later
        // changes End-of-RIB waits for still unsent, every turn (ADR-062).
        let walk = queue.v4.can_send(Work::Walk) || queue.v6.can_send(Work::Walk);
        let later = queue.v4.can_send(Work::Later) || queue.v6.can_send(Work::Later);
        if !later {
            queue.walk_run = WALK_RUN;
        }
        let (work, limit) = match (walk, later) {
            (false, false) => {
                // A walk with nothing pending yet goes round again; one
                // that has visited the whole table has ended.
                let walking = queue.v4.walk.is_some() || queue.v6.walk.is_some();
                return if walking { Turn::More } else { Turn::Stop };
            }
            (true, false) => (Work::Walk, usize::MAX),
            // An owed turn, taken before the walks were stepped: one
            // UPDATE, as below, so that the families keep taking turns.
            (false, true) if later_owed => (Work::Later, 1),
            (false, true) => (Work::Later, usize::MAX),
            (true, true) if queue.walk_run < WALK_RUN => (Work::Walk, WALK_RUN - queue.walk_run),
            (true, true) => (Work::Later, 1),
        };
        let first_v6 = queue.v6_first(work);
        let mut sent = 0;
        let mut last_v6 = None;
        for v6 in [first_v6, !first_v6] {
            if sent >= limit || *room == 0 || budget.spent() {
                break;
            }
            match self.pump_family(peer_ip, v6, sender, room, budget, work, limit - sent) {
                Ok(pumped) => {
                    *withheld |= pumped.withheld;
                    if pumped.sent > 0 {
                        sent += pumped.sent;
                        last_v6 = Some(v6);
                    }
                }
                Err(SessionGone) => return Turn::Gone,
            }
        }
        if let Some(queue) = self.outbound.get_mut(&peer_ip) {
            queue.next_first(work, last_v6);
            queue.walk_run = match work {
                Work::Walk => queue.walk_run.saturating_add(sent),
                Work::Later => 0,
            };
        }
        if sent == 0 { Turn::Stop } else { Turn::More }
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
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return Ok(Pumped::default());
        };
        let established_at = queue.established_at;
        if v6 {
            let Some(adj) = self.adj_ribs_out_v6.get_mut(&peer_ip) else {
                return Ok(Pumped::default());
            };
            let family = Family::<PrefixDecisionV6, _> {
                afi: "ipv6",
                announce: PrefixDecisionV6::Announce,
                withdraw: PrefixDecisionV6::Withdraw,
                pack: |d| UpdatePackerV6::new(peer_ip, d, max_len, peer_type, four_byte),
                end_of_rib: eor_ipv6,
            };
            pump_family(
                peer_ip,
                &family,
                &mut queue.v6,
                adj,
                sender,
                room,
                budget,
                established_at,
                work,
                limit,
            )
        } else {
            let Some(adj) = self.adj_ribs_out.get_mut(&peer_ip) else {
                return Ok(Pumped::default());
            };
            let family = Family::<PrefixDecision, _> {
                afi: "ipv4",
                announce: PrefixDecision::Announce,
                withdraw: PrefixDecision::Withdraw,
                pack: |d| UpdatePackerV4::new(peer_ip, d, max_len, peer_type, four_byte),
                end_of_rib: eor_ipv4,
            };
            pump_family(
                peer_ip,
                &family,
                &mut queue.v4,
                adj,
                sender,
                room,
                budget,
                established_at,
                work,
                limit,
            )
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
#[allow(clippy::too_many_arguments)]
fn pump_family<D, G, P>(
    peer_ip: IpAddr,
    family: &Family<D, P>,
    queue: &mut FamilyQueue<D::Addr>,
    adj: &mut AdjRibOut<D::Addr>,
    sender: &mpsc::Sender<UpdateMessage>,
    room: &mut usize,
    budget: &mut HoldBudget,
    established_at: Instant,
    work: Work,
    limit: usize,
) -> Result<Pumped, SessionGone>
where
    D: OutboundDecision,
    P: Fn(Vec<D>) -> UpdatePacker<D, G>,
    UpdatePacker<D, G>: Iterator<Item = PackedUpdate<D::Addr>>,
{
    let mut pumped = Pumped::default();
    let mut prefixes = 0_usize;
    // Enough prefixes to fill what may be sent at the last pump's packing
    // density, doubled each time a window leaves room: the prefixes left
    // unsent in a window are at most what was sent, so the work stays
    // proportional to what goes out. Never more than the hold has left.
    let mut window = limit
        .min(*room)
        .saturating_mul(queue.prefixes_per_update)
        .max(1);
    while *room > 0 {
        // RFC 4724 §2, §4: once, as soon as the initial update is out.
        if queue.end_of_rib_ready() {
            match sender.try_send((family.end_of_rib)()) {
                Ok(()) => {
                    *room -= 1;
                    queue.end_of_rib = EndOfRib::Sent;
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
        let batch = queue.window(work, window.min(budget.left()).max(1));
        if batch.is_empty() {
            break;
        }
        #[cfg(test)]
        let timed = !super::mutants::active(super::mutants::Mutant::DecisionsUntimed);
        #[cfg(not(test))]
        let timed = true;
        let mut decisions = Vec::with_capacity(batch.len());
        for (nlri, entry) in batch {
            // Building the decisions is most of an UPDATE's cost (a lookup
            // in a table-sized Adj-RIB-Out per prefix), so it is timed too:
            // what is left of the window stays pending for the next hold.
            if timed && !decisions.is_empty() && budget.pace(1) {
                break;
            }
            match adj.get(&nlri) {
                Some(route) => decisions.push((family.announce)(route.clone())),
                None if entry.was_advertised => decisions.push((family.withdraw)(nlri)),
                // Never held, and not to be: nothing to say.
                None => {
                    queue.remove(&nlri);
                    budget.spend(1);
                }
            }
        }
        if !decisions.is_empty() {
            let mut packer = (family.pack)(decisions);
            for update in packer.by_ref() {
                // RFC 4724 §4: End-of-RIB, once ready, is the next UPDATE
                // (the loop above sends it before anything else).
                #[cfg(test)]
                if queue.end_of_rib_ready() {
                    queue.end_of_rib_overtaken = true;
                }
                match sender.try_send(update.message) {
                    Ok(()) => {
                        for nlri in &update.prefixes {
                            queue.remove(nlri);
                        }
                        *room -= 1;
                        pumped.sent += 1;
                        prefixes += update.prefixes.len();
                        budget.spend(update.prefixes.len());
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
            // not advertised. Out of the Adj-RIB-Out, so the prefix (still
            // pending unless its withdrawal went out) is withdrawn if the peer
            // holds it, or dropped.
            for nlri in packer.into_withheld().0 {
                adj.withdraw(&nlri);
                pumped.withheld = true;
            }
        }
        window = window.saturating_mul(2);
    }
    if let Some(density) = prefixes.checked_div(pumped.sent) {
        queue.prefixes_per_update = density.max(1);
    }

    Ok(pumped)
}

/// Publishes `queue`'s pending counts, oldest pending age and walk progress.
/// `tables` is the size of each family's Loc-RIB, from which what a walk has
/// left is estimated.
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
    crate::metrics::set_outbound_pending(peer, "ipv4", queue.v4.pending(), v4_age);
    crate::metrics::set_outbound_pending(peer, "ipv6", queue.v6.pending(), v6_age);
    let (walked, left) = progress(queue.v4.walk, tables.0);
    crate::metrics::set_outbound_walk(peer, "ipv4", walked, left);
    let (walked, left) = progress(queue.v6.walk, tables.1);
    crate::metrics::set_outbound_walk(peer, "ipv6", walked, left);
}

/// Prefixes a walk has visited and, estimated from the size of the table
/// now, has left (both 0 with no walk).
fn progress<A: pathvector_types::IpAddress>(
    walk: Option<super::outbound_queue::TableWalk<A>>,
    table: usize,
) -> (usize, usize) {
    walk.map_or((0, 0), |w| (w.walked, table.saturating_sub(w.walked)))
}
