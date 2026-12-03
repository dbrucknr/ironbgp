//! Handles one batch of session events: the event that woke the loop plus
//! everything already queued behind it, followed by a single flush.

use std::{
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use pathvector_session::{
    message::{CeaseError, NotificationMessage},
    transport::SessionEvent,
};
use tokio::sync::{RwLock, mpsc};

use super::{
    StopSenders,
    session_control::{
        automatic_stop, handle_session_retired, handle_session_terminated, hold_down, route_reset,
        send_to_session,
    },
};
use crate::daemon::DaemonState;
use crate::lock_timing::TimedWriteGuard;

/// How long one batch may keep *taking further* queued events under the
/// write lock: a coalescing budget, not a bound on how long the lock is held.
/// The batch's first event, an event already being applied when the budget
/// runs out, and the flush at the end all run to completion, so one large
/// event (a full-table peer teardown, a session's initial dump) still holds
/// the lock for as long as it takes.
///
/// Without a budget, a busy channel never empties: with two or more peers
/// sending full tables, one batch held the lock for the whole load (5.6 s for
/// two peers, over 30 s for eight), and every gRPC read waited behind it
/// (PR-1). Events left in the channel stay queued in order, so each peer's
/// UPDATEs are still applied in sequence; the next batch takes them after
/// waiting readers have had the lock. Internal on purpose: no deployment has
/// yet shown a need for another value (review of #324).
pub(in crate::daemon) const MAX_BATCH_HOLD: Duration = Duration::from_millis(10);

/// Applies `event`, coalesces the events queued behind it, flushes once and
/// sends the session commands the batch owes. Coalescing stops once the lock
/// has been held for `max_hold` ([`MAX_BATCH_HOLD`] in the daemon).
pub(in crate::daemon) async fn on_session_events(
    peer_ip: IpAddr,
    event: SessionEvent,
    event_rx: &mut mpsc::Receiver<(IpAddr, SessionEvent)>,
    state: &Arc<RwLock<DaemonState>>,
    stop_senders: &StopSenders,
    max_hold: Duration,
) {
    // `event_batch` covers the whole lock hold: the triggering
    // event plus every event coalesced by the drain loop below.
    let mut s = crate::lock_timing::write_timed(state, "event_batch").await;
    let held_since = Instant::now();
    match event {
        SessionEvent::Established(info) => {
            // A peer held down after a max-prefix CEASE is not
            // registered, even if its session got as far as
            // Established before the stop reached it. Skipping
            // `on_established` leaves the session unregistered, so
            // `on_route_update` ignores any UPDATE already queued.
            if s.is_max_prefix_held(peer_ip) {
                tracing::info!(
                    peer = %peer_ip,
                    "held down after max-prefix — rejecting session"
                );
                // Queued before anything else may command the session
                // (`unqueued_stops.rs`).
                let _queued = s.unqueued_stops.begin(peer_ip);
                drop(s);
                send_to_session(
                    stop_senders,
                    peer_ip,
                    hold_down(CeaseError::ConnectionRejected),
                )
                .await;
                return;
            }
            s.on_established(
                peer_ip,
                info.peer_bgp_id,
                info.peer_type,
                info.peer_as,
                info.hold_time,
                &info.peer_capabilities,
                info.local_addr,
            );
            crate::metrics::on_session_established(peer_ip);
            // Snapshot RIB sizes after the full-table dump so
            // adj_rib_out reflects the session bring-up immediately.
            crate::metrics::update_rib_sizes(
                s.rib.loc_rib.len(),
                s.rib.loc_rib_v6.len(),
                &s.rib.prefixes_advertised,
            );
        }
        SessionEvent::Terminated(termination_reason) => {
            handle_session_terminated(&mut s, peer_ip, termination_reason);
            // This arm skips the end-of-batch gauge refresh below, so
            // refresh the RIB-size gauges here: the peer's routes have
            // just been flushed (GH #105).
            crate::metrics::update_rib_sizes(
                s.rib.loc_rib.len(),
                s.rib.loc_rib_v6.len(),
                &s.rib.prefixes_advertised,
            );
            // Skip the coalescing loop (no pending_decisions were touched
            // in Terminated path).
            return;
        }
        SessionEvent::Retired(_) => {
            handle_session_retired(&mut s, peer_ip, stop_senders);
            crate::metrics::update_rib_sizes(
                s.rib.loc_rib.len(),
                s.rib.loc_rib_v6.len(),
                &s.rib.prefixes_advertised,
            );
            return;
        }
        // RFC 2918 §4. The UPDATEs go into the peer's channel now; an
        // overflow is acted on with the other stalls after the batch.
        SessionEvent::RouteRefresh(afi_safi) => s.on_route_refresh(peer_ip, afi_safi),
        SessionEvent::RouteUpdate(msg) => {
            let notify_err = s.on_route_update(peer_ip, msg);
            let adj_in = s.rib.prefixes_received.get(&peer_ip).copied().unwrap_or(0);
            crate::metrics::on_route_update(peer_ip, adj_in);
            // handle_update returns Some(NotificationMessage) only for
            // conditions RFC 7606 still classifies as session-reset-worthy
            // (e.g. duplicate MP_REACH/MP_UNREACH_NLRI — Malformed Attribute
            // List). A missing well-known mandatory attribute is normally
            // NOT one of them: RFC 7606 §3(d) requires treat-as-withdraw
            // instead, and handle_update returns None for that case. The
            // exception is RFC 7606 §5.2 "Missing NLRI": an UPDATE with path
            // attributes other than MP_UNREACH_NLRI but no reachable NLRI at
            // all can't be confidently treated-as-withdraw (there's nothing
            // reliable to withdraw), so a missing-mandatory-attribute error
            // in that specific shape still resets the session here.
            if let Some(err) = notify_err {
                // Flush pending decisions for other peers before
                // tearing this one down so they don't starve.
                s.flush_pending();
                let stalled = s.take_stalled_peers();
                // A maximum-prefix Cease keeps the session down: no `StartPeer`
                // may queue its start ahead of it (`unqueued_stops.rs`).
                let queued = s.unqueued_stops.begin(peer_ip);
                drop(s);
                send_to_session(stop_senders, peer_ip, route_reset(err)).await;
                drop(queued);
                // Process any stalled peers before next iteration.
                for peer in stalled {
                    send_to_session(
                        stop_senders,
                        peer,
                        automatic_stop(CeaseError::OutOfResources),
                    )
                    .await;
                }
                return;
            }
        }
    }
    drain_and_flush(s, held_since, max_hold, event_rx, stop_senders).await;
}

/// The rest of a batch, entered holding the write lock taken for its first
/// event. Releases it before sending anything.
async fn drain_and_flush(
    mut s: TimedWriteGuard<'_, DaemonState>,
    held_since: Instant,
    max_hold: Duration,
    event_rx: &mut mpsc::Receiver<(IpAddr, SessionEvent)>,
    stop_senders: &StopSenders,
) {
    // Drain any immediately-available events to coalesce bursts
    // before flushing. This is the key mechanism for cross-UPDATE
    // NLRI batching: when many BGP UPDATEs arrive back-to-back
    // (e.g. during MRT replay or full-table session establishment),
    // we process them all into the pending_decisions buffers first,
    // then flush_pending emits fewer, larger UPDATE messages.
    //
    // The drain loop has three ways out: the channel is empty, the lock
    // has been held for `max_hold`, or a coalesced UPDATE needs a
    // NOTIFICATION. All fall through to
    // the code after the loop, so what the batch owes is sent from
    // one place. Leave the loop only with `break`: skipping that
    // code drops commands the batch has already promised.
    //
    // Peers that reconnected while held down after a max-prefix
    // CEASE; their stop is sent after the drain loop alongside the
    // stalled peers' resets
    // to avoid dropping and re-acquiring the write lock mid-iteration.
    let mut idle_hold_rejected: Vec<IpAddr> = Vec::new();
    // Set when a coalesced UPDATE ends the batch early.
    let mut notification: Option<(IpAddr, NotificationMessage)> = None;

    // Batch size drives `event_batch` lock-hold time; the loop stops
    // coalescing once the lock has been held for `max_hold` (PR-1).
    // Counted here (primary event + each coalesced one) and recorded when
    // the loop ends; the NOTIFICATION paths skip it.
    let mut batch_events: u32 = 1;

    while held_since.elapsed() < max_hold
        && let Ok((extra_ip, extra_event)) = event_rx.try_recv()
    {
        batch_events += 1;
        match extra_event {
            SessionEvent::Established(info) => {
                // Same max-prefix guard as the primary Established arm.
                if s.is_max_prefix_held(extra_ip) {
                    tracing::info!(
                        peer = %extra_ip,
                        "held down after max-prefix — rejecting session (coalesced)"
                    );
                    idle_hold_rejected.push(extra_ip);
                    continue;
                }
                s.on_established(
                    extra_ip,
                    info.peer_bgp_id,
                    info.peer_type,
                    info.peer_as,
                    info.hold_time,
                    &info.peer_capabilities,
                    info.local_addr,
                );
                // Same hook as the first-event arm: coalescing must
                // not change what gets recorded (GH #105).
                crate::metrics::on_session_established(extra_ip);
            }
            SessionEvent::Terminated(termination_reason) => {
                handle_session_terminated(&mut s, extra_ip, termination_reason);
            }
            SessionEvent::Retired(_) => {
                handle_session_retired(&mut s, extra_ip, stop_senders);
            }
            SessionEvent::RouteRefresh(afi_safi) => s.on_route_refresh(extra_ip, afi_safi),
            SessionEvent::RouteUpdate(msg) => {
                // See the primary RouteUpdate arm above: this only
                // fires for the session-reset-worthy conditions RFC
                // 7606 still calls for (not a missing mandatory
                // attribute, which is now treat-as-withdraw and
                // returns None here).
                let notify_err = s.on_route_update(extra_ip, msg);
                // Counted per UPDATE and the Adj-RIB-In gauge set from
                // live state, exactly as in the first-event arm; both
                // used to be skipped for coalesced events (GH #105).
                let adj_in = s.rib.prefixes_received.get(&extra_ip).copied().unwrap_or(0);
                crate::metrics::on_route_update(extra_ip, adj_in);
                if let Some(err) = notify_err {
                    notification = Some((extra_ip, err));
                    break;
                }
            }
        }
    }
    // After an early exit the channel may not be empty, so the
    // batch size is not recorded.
    if notification.is_none() {
        metrics::histogram!("pathvectord_event_loop_batch_events").record(f64::from(batch_events));
    }
    // Flush all accumulated outbound decisions. On the early exit
    // this keeps other peers from starving behind the teardown.
    s.flush_pending();
    crate::metrics::update_rib_sizes(
        s.rib.loc_rib.len(),
        s.rib.loc_rib_v6.len(),
        &s.rib.prefixes_advertised,
    );
    // Collect any peers whose outbound channel overflowed.  Drain
    // outside the write-lock so we don't hold it across async sends.
    let stalled = s.take_stalled_peers();
    // The hold-down stops below must be queued before anything else may
    // command their sessions (`unqueued_stops.rs`). The stalled peers'
    // `AutomaticStop` restarts its session by itself, so a start ahead of it
    // changes nothing.
    let _queued: Vec<_> = notification
        .iter()
        .map(|(peer, _)| *peer)
        .chain(idle_hold_rejected.iter().copied())
        .map(|peer| s.unqueued_stops.begin(peer))
        .collect();
    drop(s);

    // Before the other resets, so a session that is also stalled
    // still reports why it is being reset.
    if let Some((peer, err)) = notification {
        send_to_session(stop_senders, peer, route_reset(err)).await;
    }

    for peer in stalled {
        tracing::error!(
            peer = %peer,
            "closing session: outbound UPDATE channel overflowed; \
             session will re-establish and perform a fresh full-table dump"
        );
        send_to_session(
            stop_senders,
            peer,
            automatic_stop(CeaseError::OutOfResources),
        )
        .await;
    }

    for peer in idle_hold_rejected {
        send_to_session(
            stop_senders,
            peer,
            hold_down(CeaseError::ConnectionRejected),
        )
        .await;
    }
}
