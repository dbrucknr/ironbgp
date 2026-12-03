//! Sends each Established session what its [`PeerQueue`] owes, as fast as the
//! session's UPDATE queue takes it (#281).
//!
//! The pump runs under the state lock, never waits, and spawns nothing:
//!
//! - it puts as many UPDATEs on the session's queue as there is room for,
//!   building each from the Adj-RIB-Out at that moment (see
//!   `outbound_queue`), in this order: each family's initial update, its
//!   End-of-RIB the moment the last of that is accepted, then later changes.
//!   Later changes wait while End-of-RIB is owed, so they can neither overtake
//!   it nor take the room it needs, and one family's later changes never hold
//!   back the other family's initial update or End-of-RIB;
//! - if work is left, the queue is full: it asks the event loop, through
//!   [`RoomRequests`], to wait for room ([`RoomRequest::wait`]) and pump again.
//!   The event loop owns those waits, so they end with it (shutdown discards
//!   pending work, ADR-017), and a wait for a session that has ended resolves
//!   at once and is ignored ([`DaemonState::on_room`]);
//! - the event loop's heartbeat pumps every session with work left, so a lost
//!   wake-up delays sending by at most a heartbeat.
//!
//! A full queue never ends a session. A peer that stops reading is closed by
//! the RFC 9687 `SendHoldTimer`, in the session.
//!
//! Every producer marks work and then pumps: the coalescing flush
//! ([`DaemonState::flush_pending`](super::DaemonState::flush_pending) and
//! `send_decisions`), the initial dump and deferral release
//! (`dump_family_v4/v6`), and ROUTE-REFRESH.

use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

use pathvector_rib::{AdjRibOut, Route};
use pathvector_session::message::{MAX_LEN, UpdateMessage};
use pathvector_types::{Nlri, PeerType};
use tokio::sync::{Notify, mpsc, mpsc::error::TrySendError};

use super::DaemonState;
use super::outbound_queue::{EndOfRib, FamilyQueue, PeerQueue};
use crate::outbound::{
    OutboundDecision, PackedUpdate, PrefixDecision, PrefixDecisionV6, UpdatePacker, UpdatePackerV4,
    UpdatePackerV6, eor_ipv4, eor_ipv6,
};

/// How many free slots a wait for room asks for (or the whole queue, if it
/// is smaller), so that each wake-up sends a batch rather than one UPDATE.
pub(crate) const LOW_WATER: usize = 64;

/// A session whose queue filled with work still owed.
pub(crate) struct RoomRequest {
    pub(crate) peer: IpAddr,
    pub(crate) generation: u64,
    pub(crate) sender: mpsc::Sender<UpdateMessage>,
}

impl RoomRequest {
    /// Resolves once [`LOW_WATER`] slots are free, or the session's queue has
    /// closed. The slots are released before it returns: they are for the
    /// pump.
    pub(crate) async fn wait(self) -> (IpAddr, u64) {
        let slots = LOW_WATER.min(self.sender.max_capacity()).max(1);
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
}

/// How a family's decisions are made and packed.
struct Family<D: OutboundDecision, G> {
    afi: &'static str,
    announce: fn(Route<D::Addr>) -> D,
    withdraw: fn(Nlri<D::Addr>) -> D,
    pack: Box<dyn Fn(Vec<D>) -> UpdatePacker<D, G>>,
    end_of_rib: fn() -> UpdateMessage,
}

impl DaemonState {
    /// Starts the outbound state of `peer_ip`'s newly Established session,
    /// dropping any left from an earlier one.
    pub(super) fn start_peer_queue(&mut self, peer_ip: IpAddr) {
        self.outbound_generation += 1;
        self.outbound.insert(
            peer_ip,
            PeerQueue::new(self.outbound_generation, Instant::now()),
        );
        crate::metrics::clear_outbound(peer_ip);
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

    /// Marks what `decisions` and `decisions_v6` change as owed to `peer_ip`,
    /// then pumps. The decisions have already been applied to the peer's
    /// Adj-RIB-Out; only their prefixes matter here.
    pub(super) fn mark_and_pump(
        &mut self,
        peer_ip: IpAddr,
        decisions: &[PrefixDecision],
        decisions_v6: &[PrefixDecisionV6],
    ) {
        let now = Instant::now();
        let Some(queue) = self.peer_queue(peer_ip) else {
            return;
        };
        // Whether the peer held the prefix is not known from a decision, so
        // `true` (see `Entry::was_advertised`).
        queue.v4.dirty.begin_batch(now);
        for nlri in decisions.iter().filter_map(OutboundDecision::nlri) {
            queue.v4.dirty.mark(nlri, true);
        }
        queue.v6.dirty.begin_batch(now);
        for nlri in decisions_v6.iter().filter_map(OutboundDecision::nlri) {
            queue.v6.dirty.mark(nlri, true);
        }
        self.pump_peer(peer_ip);
    }

    /// Whether any session has work owed.
    pub(crate) fn has_outbound_work(&self) -> bool {
        self.outbound.values().any(PeerQueue::has_work)
    }

    /// Pumps every session with work owed: the heartbeat's fallback for a
    /// wake-up that never came.
    pub(crate) fn pump_all(&mut self) {
        let peers: Vec<IpAddr> = self
            .outbound
            .iter()
            .filter(|(_, q)| q.has_work())
            .map(|(&peer, _)| peer)
            .collect();
        for peer in peers {
            self.pump_peer(peer);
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

    /// Publishes every session's pending counts and oldest pending age.
    pub(crate) fn publish_outbound_metrics(&mut self) {
        let now = Instant::now();
        for (&peer, queue) in &mut self.outbound {
            publish(peer, queue, now);
        }
    }

    /// Sends `peer_ip` as much of what it is owed as its queue has room for.
    /// See the module documentation.
    pub(crate) fn pump_peer(&mut self, peer_ip: IpAddr) {
        let Some(sender) = self.update_senders.get(&peer_ip) else {
            return;
        };
        let Some(queue) = self.outbound.get_mut(&peer_ip) else {
            return;
        };
        if !queue.has_work() {
            return;
        }
        let (Some(adj_v4), Some(adj_v6)) = (
            self.adj_ribs_out.get_mut(&peer_ip),
            self.adj_ribs_out_v6.get_mut(&peer_ip),
        ) else {
            return;
        };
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

        let v4 = Family::<PrefixDecision, _> {
            afi: "ipv4",
            announce: PrefixDecision::Announce,
            withdraw: PrefixDecision::Withdraw,
            pack: Box::new(move |d| UpdatePackerV4::new(peer_ip, d, max_len, peer_type, four_byte)),
            end_of_rib: eor_ipv4,
        };
        let v6 = Family::<PrefixDecisionV6, _> {
            afi: "ipv6",
            announce: PrefixDecisionV6::Announce,
            withdraw: PrefixDecisionV6::Withdraw,
            pack: Box::new(move |d| UpdatePackerV6::new(peer_ip, d, max_len, peer_type, four_byte)),
            end_of_rib: eor_ipv6,
        };

        let mut room = sender.capacity();
        let v6_first = queue.v6_first;
        queue.v6_first = !v6_first;
        let established_at = queue.established_at;
        let mut withheld = false;
        let mut gone = false;
        // Each family's initial update and End-of-RIB first, then later
        // changes: so one family's later changes never hold back the other's
        // End-of-RIB (RFC 4724 §4).
        'pump: for stage in [Stage::InitialUpdate, Stage::All] {
            for serve_v6 in [v6_first, !v6_first] {
                let pumped = if serve_v6 {
                    pump_family(
                        peer_ip,
                        &v6,
                        &mut queue.v6,
                        adj_v6,
                        sender,
                        &mut room,
                        established_at,
                        stage,
                    )
                } else {
                    pump_family(
                        peer_ip,
                        &v4,
                        &mut queue.v4,
                        adj_v4,
                        sender,
                        &mut room,
                        established_at,
                        stage,
                    )
                };
                if let Ok(p) = pumped {
                    withheld |= p.withheld;
                } else {
                    gone = true;
                    break 'pump;
                }
            }
        }

        if gone {
            // Its `Terminated` is on the way; the next session starts over.
            queue.close();
        } else if queue.has_work() && !queue.waiting {
            queue.waiting = true;
            crate::metrics::on_outbound_queue_full(peer_ip);
            self.room.push(RoomRequest {
                peer: peer_ip,
                generation: queue.generation,
                sender: sender.clone(),
            });
        }
        publish(peer_ip, queue, Instant::now());
        if withheld {
            self.sync_advertised(peer_ip);
        }
    }
}

/// Which of a family's work a pass of [`pump_family`] may send.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The initial update and its End-of-RIB only.
    InitialUpdate,
    /// Everything, End-of-RIB still first.
    All,
}

/// Sends what one family owes, while there is `room`, in this order: the
/// initial update (the prefixes the dump marked), End-of-RIB the moment the
/// last of them is accepted, then later changes. While End-of-RIB is owed,
/// later changes wait, so they can neither go out ahead of it nor take the
/// room it needs (RFC 4724 §4: "The End-of-RIB marker MUST be sent ... once
/// it completes the initial routing update").
#[allow(clippy::too_many_arguments)]
fn pump_family<D, G>(
    peer_ip: IpAddr,
    family: &Family<D, G>,
    queue: &mut FamilyQueue<D::Addr>,
    adj: &mut AdjRibOut<D::Addr>,
    sender: &mpsc::Sender<UpdateMessage>,
    room: &mut usize,
    established_at: Instant,
    stage: Stage,
) -> Result<Pumped, SessionGone>
where
    D: OutboundDecision,
    UpdatePacker<D, G>: Iterator<Item = PackedUpdate<D::Addr>>,
{
    let mut pumped = Pumped::default();
    let (mut updates, mut prefixes) = (0_usize, 0_usize);
    // Enough prefixes to fill the room at the last pump's packing density,
    // doubled each time a window leaves room: the prefixes left unsent in a
    // window are at most what was sent, so the work stays proportional to
    // what goes out.
    let mut window = room.saturating_mul(queue.prefixes_per_update).max(1);
    if stage == Stage::InitialUpdate && queue.initial_update_before().is_none() {
        return Ok(pumped);
    }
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
            if stage == Stage::InitialUpdate {
                break;
            }
            continue;
        }
        let batch = queue
            .dirty
            .window_before(window, queue.initial_update_before());
        if batch.is_empty() {
            break;
        }
        let mut decisions = Vec::with_capacity(batch.len());
        for (nlri, entry) in batch {
            match adj.get(&nlri) {
                Some(route) => decisions.push((family.announce)(route.clone())),
                None if entry.was_advertised => decisions.push((family.withdraw)(nlri)),
                // Never held, and not to be: nothing to say.
                None => {
                    queue.dirty.remove(&nlri);
                }
            }
        }
        if !decisions.is_empty() {
            let mut packer = (family.pack)(decisions);
            for update in packer.by_ref() {
                match sender.try_send(update.message) {
                    Ok(()) => {
                        for nlri in &update.prefixes {
                            queue.dirty.remove(nlri);
                        }
                        *room -= 1;
                        updates += 1;
                        prefixes += update.prefixes.len();
                        crate::metrics::on_update_sent(peer_ip);
                    }
                    // Room was taken since it was counted (a wait for room
                    // holds slots while it gathers them).
                    Err(TrySendError::Full(_)) => *room = 0,
                    Err(TrySendError::Closed(_)) => return Err(SessionGone),
                }
                if *room == 0 {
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
    if let Some(density) = prefixes.checked_div(updates) {
        queue.prefixes_per_update = density.max(1);
    }

    Ok(pumped)
}

/// Publishes `queue`'s pending counts and oldest pending age.
fn publish(peer: IpAddr, queue: &mut PeerQueue, now: Instant) {
    let age = |at: Option<Instant>| at.map_or(0.0, |at| now.duration_since(at).as_secs_f64());
    let v4_age = age(queue.v4.dirty.oldest_marked_at());
    let v6_age = age(queue.v6.dirty.oldest_marked_at());
    crate::metrics::set_outbound_pending(peer, "ipv4", queue.v4.dirty.len(), v4_age);
    crate::metrics::set_outbound_pending(peer, "ipv6", queue.v6.dirty.len(), v6_age);
}
