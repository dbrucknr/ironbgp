//! The driving adapter for BGP: one `select!` over session events and timers.
//!
//! This loop decides *when* to call into [`DaemonState`] and delivers the
//! session commands that result. The routing decisions themselves are
//! `DaemonState` methods.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use futures::{StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use ironbgp_session::transport::{SessionCommand, SessionEvent};
use tokio::sync::{RwLock, mpsc, oneshot, watch};

use super::DaemonState;
use crate::supervision::health::{HEARTBEAT_INTERVAL, Heartbeat};

pub(in crate::daemon) mod batch;
mod forward;
mod session_control;
mod timers;

pub(super) use forward::forward_events;
#[cfg(test)]
pub(super) use session_control::handle_session_terminated;
#[cfg(test)]
pub(in crate::daemon) use timers::{on_heartbeat, on_max_prefix_idle_expired};

/// Each peer's session command channel, shared with the command processor.
pub(super) type StopSenders = Mutex<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>;

/// [`run_event_loop_with_heartbeat`] with nothing watching.
#[cfg(test)]
pub(crate) async fn run_event_loop(
    event_rx: mpsc::Receiver<(IpAddr, SessionEvent)>,
    state: Arc<RwLock<DaemonState>>,
    stop_senders: Arc<StopSenders>,
    fib_change_rx: Option<watch::Receiver<()>>,
) {
    run_event_loop_with_heartbeat(
        event_rx,
        state,
        stop_senders,
        fib_change_rx,
        Heartbeat::default(),
    )
    .await;
}

/// The events sessions send, as the loop reads them.
pub(crate) type Events = mpsc::Receiver<(IpAddr, SessionEvent)>;

/// A request that the loop stop after the event it is on, handing over what it
/// reads: the answer to it is the receiver, with whatever has not been read.
///
/// For shutdown, which then reads the sessions' last events itself. Nothing
/// the loop would have done with them (routes withdrawn, UPDATEs sent to other
/// peers) happens.
pub(crate) type Quiesce = oneshot::Receiver<oneshot::Sender<Events>>;

/// [`run_event_loop_quiescable`] that is never asked to stop.
#[cfg(test)]
pub(crate) async fn run_event_loop_with_heartbeat(
    event_rx: Events,
    state: Arc<RwLock<DaemonState>>,
    stop_senders: Arc<StopSenders>,
    fib_change_rx: Option<watch::Receiver<()>>,
    heartbeat: Heartbeat,
) {
    run_event_loop_quiescable(
        event_rx,
        state,
        stop_senders,
        fib_change_rx,
        heartbeat,
        None,
    )
    .await;
}

/// Runs until `event_rx` closes or `quiesce` asks it to stop, beating
/// `heartbeat` each time round and at least every [`HEARTBEAT_INTERVAL`] while
/// idle. A loop that is stuck in a handler, or cannot get the state lock,
/// stops beating.
///
/// It also owns the waits for room in sessions' UPDATE queues (see
/// `daemon::pump`): futures held here, not spawned tasks, so stopping the
/// loop drops them, and with them the sending of whatever is still owed
/// (ADR-017: work in flight is discarded, not drained).
pub(crate) async fn run_event_loop_quiescable(
    mut event_rx: Events,
    state: Arc<RwLock<DaemonState>>,
    stop_senders: Arc<StopSenders>,
    mut fib_change_rx: Option<watch::Receiver<()>>,
    heartbeat: Heartbeat,
    mut quiesce: Option<Quiesce>,
) {
    // Set when asked to stop: where to send the receiver.
    let mut handover = None;
    // For the negative control that puts back the 15 s tick (#512).
    #[cfg(test)]
    let tick_origin = tokio::time::Instant::now();

    // Wakes an idle loop so that it beats. Under load, each iteration does.
    let mut heartbeat_timer = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Sessions whose UPDATE queue filled with work still owed, and the waits
    // for room in them. Each resolves to the peer and session it was for.
    let room_requests = Arc::clone(&state.read().await.room);
    let mut room: FuturesUnordered<BoxFuture<'static, (IpAddr, u64)>> = FuturesUnordered::new();
    // Rung when a hold made outside the loop ends sooner than the MRAI
    // wake-up it is waiting for (#512).
    let mrai_wake = Arc::clone(&state.read().await.mrai_wake);
    // Re-runs of selection a kernel routing-table change still owes (#421),
    // one bounded hold at a time; a loop that replaces another picks them up.
    let mut fib_recompute_owed = state.read().await.fib_recompute_owed();

    loop {
        heartbeat.beat();

        // `std::future::pending()` for the None branch ensures the select arm
        // is compiled in but never resolves, keeping the loop alive on the
        // BGP event path alone.
        let fib_changed = async {
            match fib_change_rx.as_mut() {
                Some(rx) => rx.changed().await,
                None => std::future::pending().await,
            }
        };

        // A request that was dropped unanswered is no request.
        let stop_requested = async {
            match quiesce.as_mut() {
                Some(request) => request.await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            asked = stop_requested => match asked {
                Ok(reply) => {
                    handover = Some(reply);
                    break;
                }
                Err(_) => quiesce = None,
            },

            event = event_rx.recv() => {
                let Some((peer_ip, event)) = event else { break; };
                batch::on_session_events(peer_ip, event, &mut event_rx, &state, &stop_senders, batch::MAX_BATCH_HOLD).await;
            }

            Ok(()) = fib_changed => fib_recompute_owed = timers::on_fib_change(&state).await,

            // Ready at once while owed: `select!` picks among ready branches
            // at random, so sessions' events and timers interleave.
            () = std::future::ready(()), if fib_recompute_owed => {
                fib_recompute_owed = timers::on_fib_recompute(&state).await;
            }

            // A pump, here or under a management request, left work owed to a
            // session whose queue is full: wait for room in it.
            () = room_requests.requested() => {
                for request in room_requests.take() {
                    room.push(Box::pin(request.wait()));
                }
            }

            Some((peer, generation)) = room.next(), if !room.is_empty() => {
                timers::on_room(&state, peer, generation).await;
            }

            // RFC 4724 §4.2 — GR deadline timer.  Fire whenever the earliest
            // active deadline is reached.  If there are no active GR windows the
            // future is `pending()` so this branch never wakes the select.
            () = async {
                let earliest = state.read().await.gr.earliest_deadline();
                match earliest {
                    Some(d) => tokio::time::sleep_until(d.into()).await,
                    None    => std::future::pending::<()>().await,
                }
            } => timers::on_gr_deadline(&state).await,

            // RFC 8538 §4.1 stale timer. Separate from the Restart Time above:
            // it keeps running after the session is back.
            () = async {
                let earliest = state.read().await.gr.next_stale_deadline();
                match earliest {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None    => std::future::pending::<()>().await,
                }
            } => timers::on_stale_timer(&state).await,

            // RFC 4724 §4.1 — Selection_Deferral_Timer.  Fires once, at
            // whichever family still hasn't released by the deadline (path
            // (b) — the wait-set-satisfied path (a) is driven reactively by
            // `recompute_selection_deferral` on EOR receipt / establishment /
            // permanent removal, not by this timer). `pending_deadline()`
            // returns `None` once both families are released, or when the
            // feature is disabled, so this branch is dormant in the common
            // case.
            () = async {
                let deadline = state.read().await.selection_deferral.pending_deadline();
                match deadline {
                    Some(d) => tokio::time::sleep_until(d.into()).await,
                    None    => std::future::pending::<()>().await,
                }
            } => timers::on_selection_deferral_expired(&state).await,

            // RFC 4724 §4.1 — a released family's deferred route selection,
            // one bounded hold at a time (ADR-089). Ready at once while owed,
            // like the re-runs above; dormant otherwise. The release itself
            // happens under an event or the timer above, which take the
            // first step.
            () = async {
                let owed = state.read().await.selection_owed();
                if !owed {
                    std::future::pending::<()>().await;
                }
            } => timers::on_selection_step(&state).await,

            // Max-prefix idle-hold expiry timer.  When no
            // idle-hold is active, `pending()` keeps this branch dormant.
            //
            // The deadline is read with a temporary read guard (no local
            // binding) so the lock is released before the sleep begins.
            // Holding a read guard across the await would deadlock the
            // event arm which needs a write lock.
            () = async {
                let earliest = state.read().await.max_prefix_idle.values().copied().min();
                match earliest {
                    Some(d) => tokio::time::sleep_until(d.into()).await,
                    None    => std::future::pending::<()>().await,
                }
            } => timers::on_max_prefix_idle_expired(&state, &stop_senders).await,

            // RFC 4271 §9.2.1.1: "the last route selected SHALL be advertised
            // at the end of MinRouteAdvertisementIntervalTimer". Wakes when
            // the first held-back destination's interval ends, not on a tick
            // (#512: a 15 s tick added up to 15 s to a 30 s interval);
            // dormant while nothing is held. Read with a temporary guard, as
            // above.
            () = async {
                let next = state.read().await.next_mrai_release();
                #[cfg(test)]
                let next = next.map(|d| mrai_release_on_tick(tick_origin, d));
                match next {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None    => std::future::pending::<()>().await,
                }
            } => timers::on_mrai_release(&state).await,

            // A sooner release than the one waited for above: go round, and
            // read it again.
            () = mrai_wake.notified() => {}

            // Idle or not, show that the state lock can still be had: a
            // loop that cannot take it can process nothing. Also the fallback
            // for a lost wake-up of the outbound pump.
            _ = heartbeat_timer.tick() => timers::on_heartbeat(&state).await,
        }
    }
    if let Some(reply) = handover {
        // The asker may have given up; then nothing reads the events.
        let _ = reply.send(event_rx);
    }
}

/// Under `Mutant::MraiReleasedOnTick`, the first 15 s tick from `origin` at
/// or after `due`, as the interval timer before #512 released; else `due`.
#[cfg(test)]
fn mrai_release_on_tick(
    origin: tokio::time::Instant,
    due: tokio::time::Instant,
) -> tokio::time::Instant {
    use super::mutants::{Mutant, active};
    if !active(Mutant::MraiReleasedOnTick) {
        return due;
    }
    let tick = super::MRAI / 2;
    let after = due.saturating_duration_since(origin).as_nanos();
    let ticks = after.div_ceil(tick.as_nanos());
    origin + tick * u32::try_from(ticks).unwrap_or(u32::MAX)
}
