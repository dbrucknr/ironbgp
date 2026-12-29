//! Handlers for the event loop's non-session wake-ups: FIB changes, the
//! Graceful Restart, selection-deferral, max-prefix and MRAI timers, room in a
//! session's UPDATE queue, and the heartbeat.

use std::{net::IpAddr, sync::Arc, time::Instant};

use ironbgp_session::transport::SessionCommand;
use tokio::sync::{RwLock, mpsc::error::TrySendError};

use super::super::pump::Wake;
use super::StopSenders;
use crate::daemon::DaemonState;

/// The kernel routing table changed: next-hop reachability may have too.
/// Returns whether re-runs of selection are still owed (#421).
pub(super) async fn on_fib_change(state: &Arc<RwLock<DaemonState>>) -> bool {
    let mut s = crate::lock_timing::write_timed(state, "fib_change").await;
    s.on_fib_change();
    s.flush_pending();
    s.fib_recompute_owed()
}

/// One more bounded step of the re-runs a kernel change owes. Returns
/// whether more are owed.
pub(super) async fn on_fib_recompute(state: &Arc<RwLock<DaemonState>>) -> bool {
    let owed = {
        let mut s = crate::lock_timing::write_timed(state, "fib_recompute").await;
        s.step_fib_recompute();
        s.flush_pending();
        s.fib_recompute_owed()
    };
    // Each step is ready at once: let the rest of the runtime in between.
    tokio::task::yield_now().await;
    owed
}

/// RFC 4724 §4.2: one or more Graceful Restart windows reached their deadline.
pub(super) async fn on_gr_deadline(state: &Arc<RwLock<DaemonState>>) {
    let now = tokio::time::Instant::now();
    let mut s = crate::lock_timing::write_timed(state, "gr_deadline").await;
    let expired = s.gr.drain_expired(now);
    for peer_ip in expired {
        s.on_gr_deadline_expired(peer_ip);
    }
    // The expired peers' routes have left the Loc-RIB; the other peers were
    // sent their withdrawals directly, so this flushes nothing more, but it
    // publishes the Loc-RIB size, as every write that changes it does (#459).
    s.flush_pending();
}

/// RFC 8538 §4.1: some routes have been stale for their peer's stale time.
pub(super) async fn on_stale_timer(state: &Arc<RwLock<DaemonState>>) {
    let mut s = crate::lock_timing::write_timed(state, "stale_timer").await;
    s.on_stale_timer(tokio::time::Instant::now());
    s.flush_pending();
}

/// RFC 4724 §4.1: the Selection_Deferral_Timer expired.
pub(super) async fn on_selection_deferral_expired(state: &Arc<RwLock<DaemonState>>) {
    // Before the lock is taken: no line is logged under it that need not be
    // (ADR-080).
    tracing::warn!(
        "RFC 4724 §4.1: selection-deferral timer expired — \
         releasing any still-deferred address family unconditionally"
    );
    let mut s = crate::lock_timing::write_timed(state, "selection_deferral").await;
    s.force_release_selection_deferral();
    s.flush_pending();
}

/// One more bounded step of the route selection a released family owes
/// (RFC 4724 §4.1, ADR-089).
pub(super) async fn on_selection_step(state: &Arc<RwLock<DaemonState>>) {
    {
        let mut s = crate::lock_timing::write_timed(state, "selection_step").await;
        s.step_selection();
        s.flush_pending();
    }
    // Each step is ready at once: let the rest of the runtime in between.
    tokio::task::yield_now().await;
}

/// A max-prefix idle-hold expired (RFC 4271 §8.1.3 `IdleHoldTimer_Expires`).
pub(in crate::daemon) async fn on_max_prefix_idle_expired(
    state: &Arc<RwLock<DaemonState>>,
    stop_senders: &StopSenders,
) {
    let now = Instant::now();
    let mut s = crate::lock_timing::write_timed(state, "max_prefix_idle").await;
    let expired: Vec<IpAddr> = s
        .max_prefix_idle
        .iter()
        .filter(|(_, deadline)| *deadline <= &now)
        .map(|(ip, _)| *ip)
        .collect();
    let mut restarted = Vec::new();
    for peer_ip in expired {
        s.max_prefix_idle.remove(&peer_ip);
        // A peer being removed has been sent its stop already.
        if s.pending_removal.contains(&peer_ip) {
            continue;
        }
        let session = stop_senders.lock().unwrap().get(&peer_ip).cloned();
        let Some(session) = session else { continue };
        // Sent without releasing the state lock, so a concurrent
        // `RemovePeer` cannot queue its stop ahead of this start.
        // That rules out waiting for room in the channel.
        if let Err(TrySendError::Full(_)) = session.try_send(SessionCommand::Start) {
            s.max_prefix_idle
                .insert(peer_ip, now + std::time::Duration::from_millis(100));
            continue;
        }
        restarted.push(peer_ip);
    }
    drop(s);
    for peer_ip in restarted {
        tracing::info!(
            peer = %peer_ip,
            "max-prefix idle-hold expired — restarting session"
        );
    }
}

/// RFC 4271 §9.2.1.1: the first held-back destination's interval has ended;
/// release every one whose interval has.
pub(super) async fn on_mrai_release(state: &Arc<RwLock<DaemonState>>) {
    let mut s = crate::lock_timing::write_timed(state, "mrai").await;
    // Flush any coalesced decisions before MRAI processing so the
    // MRAI check sees the fully-accumulated outbound state.
    s.flush_pending();
    // Unconditionally: it also moves the wake-up past a hold that was
    // cancelled (`MraiTracker::take_ready`), which would otherwise leave the
    // loop waking at once, forever.
    s.flush_mrai_pending();
    // flush_mrai_pending calls propagate_to_all_peers which
    // buffers; drain those decisions now.
    s.flush_pending();
}

/// A wait for room in `peer`'s UPDATE queue, made for session `generation`,
/// is over: pump it again (see `daemon::pump`).
pub(super) async fn on_room(state: &Arc<RwLock<DaemonState>>, wake: Wake) {
    let mut s = crate::lock_timing::write_timed(state, "outbound_pump").await;
    s.on_room(wake);
}

/// The heartbeat: shows that the state lock can still be had, pumps any
/// session with work owed, in case a wake-up was lost, and refreshes how long
/// the daemon has waited for `CompleteReplay` and how large the RTR cache's
/// answers have come. It also publishes how the log's queue stands and how much
/// memory is in use, and logs the originated-route summary when one is due, how
/// many routes were refused or not sent, and messages repeated, since the last
/// line about them, what has changed about the limit on originated routes, and
/// what is wrong with each peer.
pub(in crate::daemon) async fn on_heartbeat(state: &Arc<RwLock<DaemonState>>) {
    crate::log_output::publish_metrics();
    crate::panic_hook::publish_metrics();
    crate::memory::publish_metrics();
    let (summary, refused, messages, limit, conditions, work, settle) = {
        let s = state.read().await;
        crate::daemon::replay::publish_replay_wait(&s);
        let summary = s.route_activity.summarize(
            Instant::now(),
            s.rib.originated_routes.len(),
            s.rib.originated_routes_v6.len(),
        );
        #[cfg(test)]
        if crate::daemon::mutants::active(
            crate::daemon::mutants::Mutant::OriginatedLimitLoggedUnderTheLock,
        ) {
            s.originated_limit.log_changes(Instant::now());
        }
        s.publish_rpki_answer_records();
        crate::metrics::set_shared_attribute_sets(s.received_attrs.len(), s.originated_attrs.len());
        // Counts the tables keep: O(peers), no walk of a table.
        crate::metrics::set_stored_routes(
            s.adj_ribs_in
                .values()
                .map(ironbgp_rib::AdjRibIn::len)
                .sum::<usize>()
                + s.adj_ribs_in_v6
                    .values()
                    .map(ironbgp_rib::AdjRibIn::len)
                    .sum::<usize>(),
            s.rib.loc_rib.candidates_len() + s.rib.loc_rib_v6.candidates_len(),
            ironbgp_rib::live_records(),
        );
        crate::metrics::set_peer_slots(s.rib.loc_rib.peer_slots(), s.rib.loc_rib_v6.peer_slots());
        if let Some(tick) = ironbgp_rib::invariants::tick() {
            s.check_invariants(tick);
        }
        (
            summary,
            s.take_refused_summaries(Instant::now()),
            s.take_message_summaries(Instant::now()),
            Arc::clone(&s.originated_limit),
            Arc::clone(&s.peer_conditions),
            s.has_outbound_work(),
            s.received_attrs.settle_due(),
        )
    };
    // After the lock is released: a log reader that stalls must not hold up a
    // writer of the state (ADR-080, #623).
    if let Some(summary) = summary {
        summary.log();
    }
    crate::daemon::refused_routes::log_summaries(refused);
    crate::daemon::repeated_messages::log_summaries(messages);
    crate::unsent_routes::log_due(Instant::now());
    limit.log_changes(Instant::now());
    conditions.publish();
    // Once a quiet spell starts, the received-attribute sets every table has
    // let go of since the last sweep are freed (ADR-104).
    if settle {
        crate::lock_timing::write_timed(state, "received_attrs_settle")
            .await
            .settle_received_attrs();
    }
    if !work {
        return;
    }
    let mut s = crate::lock_timing::write_timed(state, "outbound_heartbeat").await;
    s.pump_all();
    s.publish_outbound_metrics();
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::time::Instant;

    use tokio::sync::RwLock;

    use crate::daemon::tests::make_state;
    use crate::log_capture::{capture, capture_lock_state};
    use crate::route_log::{RouteActivity, SUMMARY_INTERVAL};

    /// ADR-080: the heartbeat writes the originated-route summary once one is
    /// due, and not again until something changes.
    #[tokio::test(flavor = "current_thread")]
    async fn the_heartbeat_writes_the_route_summary_when_one_is_due() {
        let (mut state, _receivers) =
            make_state(64497, &[(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 64496)]);
        // The last summary was an interval ago, so the next one is due now.
        state.route_activity = RouteActivity::new(
            Instant::now()
                .checked_sub(SUMMARY_INTERVAL)
                .expect("the clock is past one interval"),
        );
        state.route_activity.originated(false, 7);
        let state = Arc::new(RwLock::new(state));
        let (captured, _guard) =
            capture(tracing_subscriber::EnvFilter::new("ironbgpd::route=info"));

        super::on_heartbeat(&state).await;
        super::on_heartbeat(&state).await;

        let line = captured.one("originated routes changed");
        assert_eq!(line.field("originated_ipv4"), Some("7"));
    }

    /// Both memory gauges are refreshed, and without waiting for the state
    /// lock, which is held here throughout.
    #[cfg(all(target_os = "linux", not(feature = "dhat-heap")))]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_heartbeat_publishes_the_memory_in_use_without_the_state_lock() {
        let (state, _receivers) =
            make_state(64497, &[(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 64496)]);
        let state = Arc::new(RwLock::new(state));
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let _recording = metrics::set_default_local_recorder(&recorder);

        let _held = state.write().await;
        let second = std::time::Duration::from_secs(1);
        let beat = tokio::time::timeout(second, super::on_heartbeat(&state)).await;
        assert!(beat.is_err(), "the lock was not held");

        let published: Vec<_> = recorder
            .snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(key, ..)| key.key().name().to_owned())
            .collect();
        for name in [
            "ironbgpd_memory_allocated_bytes",
            "ironbgpd_memory_resident_bytes",
        ] {
            assert!(published.iter().any(|n| n == name), "{name}: {published:?}");
        }
    }

    /// The heartbeat pumps a session whose wake-up was lost: its queue was
    /// full, has been read, and the wait for room never came back.
    #[tokio::test(flavor = "current_thread")]
    async fn the_heartbeat_pumps_a_session_whose_wake_up_was_lost() {
        let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let (mut state, _receivers) = make_state(64497, &[(peer, 64496)]);
        let (updates, mut queue) = tokio::sync::mpsc::channel(1);
        let filler = ironbgp_session::message::UpdateMessage {
            withdrawn: vec!["0.0.0.0/0".parse().unwrap()],
            attributes: vec![],
            announced: vec![],
        };
        updates.try_send(filler).unwrap();
        state.update_senders.insert(peer, updates);
        // Owes an End-of-RIB, and has no room for it.
        state.on_established(
            peer,
            Ipv4Addr::new(192, 0, 2, 10),
            ironbgp_types::PeerType::External,
            64496,
            90,
            &[],
            None,
        );
        state.flush_pending();
        let first = queue.try_recv().unwrap();
        assert!(!first.withdrawn.is_empty(), "not the filler");
        assert!(queue.try_recv().is_err(), "there was room for one");
        assert!(state.has_outbound_work(), "nothing is owed");
        let state = Arc::new(RwLock::new(state));

        super::on_heartbeat(&state).await;

        let sent = queue.try_recv().expect("the heartbeat pumps the session");
        // RFC 4724 §2: End-of-RIB is an UPDATE with nothing in it.
        assert!(sent.withdrawn.is_empty() && sent.announced.is_empty());
    }

    /// Issue #623: the summary is logged with the state lock released, so an
    /// output that blocks, whatever it is, cannot hold up a writer.
    #[tokio::test(flavor = "current_thread")]
    async fn the_heartbeat_logs_the_summary_with_the_lock_released() {
        let (mut state, _receivers) = make_state(64497, &[]);
        state.route_activity = RouteActivity::new(
            Instant::now()
                .checked_sub(SUMMARY_INTERVAL)
                .expect("the clock is past one interval"),
        );
        state.route_activity.originated(false, 1);
        let state = Arc::new(RwLock::new(state));
        let (states, _guard) = capture_lock_state(&state);
        super::on_heartbeat(&state).await;
        states.assert_released("originated routes changed");
    }

    /// ADR-080, for the selection-deferral timer's line.
    #[tokio::test(flavor = "current_thread")]
    async fn the_selection_deferral_line_is_logged_with_the_lock_released() {
        let (state, _receivers) = make_state(64497, &[]);
        let state = Arc::new(RwLock::new(state));
        let (states, _guard) = capture_lock_state(&state);
        super::on_selection_deferral_expired(&state).await;
        states.assert_released("RFC 4724 §4.1: selection-deferral timer expired");
    }
}
