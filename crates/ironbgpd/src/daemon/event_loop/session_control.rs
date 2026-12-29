//! The outbound side of the event loop: the commands it sends to sessions,
//! and the teardown handling that decides what is owed to them.

use std::net::IpAddr;

use ironbgp_session::{
    fsm::SessionInfo,
    message::{CeaseError, NotificationError, NotificationMessage},
    transport::{SessionCommand, TerminationReason, UpdateSender},
};

use super::StopSenders;
use crate::daemon::{
    DaemonState, max_prefix_cease::is_max_prefix_cease, session_queue::queue_commands,
};
use crate::proto;

/// Handles one [`SessionEvent::Retired`](ironbgp_session::transport::SessionEvent::Retired):
/// purges a peer that `RemovePeer` marked — its routes, then every piece of
/// per-peer state, including the command sender.
///
/// Only this event completes a removal, and it is the last one a session
/// emits. Until it is handled the address stays taken (`AddPeer` is ignored),
/// so no event of the removed session can be mistaken for one of a later
/// session at the same address.
pub(super) fn handle_session_retired(
    s: &mut DaemonState,
    peer_ip: IpAddr,
    stop_senders: &StopSenders,
) {
    if !s.pending_removal.contains(&peer_ip) {
        handle_session_task_death(s, peer_ip, stop_senders);
        return;
    }
    // Capture identity fields while they are still in the RIB.  on_terminated
    // clears session-level state (peer_types, hold_times, etc.); remove_peer
    // clears everything including peer_remote_as.  Both run below.
    let removal_identity = s
        .rib
        .peer_remote_as
        .get(&peer_ip)
        .copied()
        .map(|remote_as| (remote_as, s.rib.local_as));
    // Skip the teardown if `Terminated` has done it and no later session has
    // been Established since: it would find nothing left to change.
    let torn_down =
        s.removal_torn_down.remove(&peer_ip) && !s.rib.peer_types.contains_key(&peer_ip);
    if !torn_down {
        s.bmp.lost(peer_ip);
        // For a session that had no `Terminated` to report, such as one that
        // was between sessions with routes retained.  Suppress the
        // intermediate Changed(None) broadcast — the explicit Removed event
        // below is the authoritative notification.
        s.on_terminated(peer_ip, TerminationReason::OperatorStop(None), false);
    }
    s.pending_removal.remove(&peer_ip);
    // Permanent removal: erase all per-peer state so the peer no longer
    // appears in gRPC responses and remove the stop sender so no further
    // commands can be sent to this session.
    s.remove_peer(peer_ip);
    stop_senders.lock().unwrap().remove(&peer_ip);
    // Broadcast a Removed event carrying the last-known remote_as and
    // local_as so watch_peers subscribers can identify the removed peer
    // without re-reading a snapshot that no longer contains it.
    if let Some((remote_as, local_as)) = removal_identity {
        let _ = s.peer_tx.send(proto::PeerEvent {
            r#type: proto::PeerEventType::Removed as i32,
            peer: Some(proto::PeerState {
                address: peer_ip.to_string(),
                remote_as,
                local_as,
                ..Default::default()
            }),
            daemon_instance_id: String::new(),
        });
    }
}

/// A session task ended without being retired: it died (panicked, or
/// returned where it must not), and this was the last event from it (ADR-032).
///
/// To the peer, its connection closed without a NOTIFICATION, and so it is
/// handled: an Established session is torn down as
/// [`TerminationReason::Unclean`], which deletes the peer's routes or, if the
/// peer advertised Graceful Restart, retains them as stale (RFC 4724 §4.2).
/// A session that was not Established has nothing to tear down: its last
/// `Terminated`, if any, has been handled, and a restart window that is open
/// keeps its deadline. The command processor then spawns a replacement once
/// its backoff has passed.
fn handle_session_task_death(s: &mut DaemonState, peer_ip: IpAddr, stop_senders: &StopSenders) {
    // Without a sender, `RemovePeer` knows to complete the removal itself, and
    // the command processor knows the peer needs a replacement.
    stop_senders.lock().unwrap().remove(&peer_ip);
    s.record_dead_session(peer_ip);
    if !s.adj_ribs_in.contains_key(&peer_ip) {
        // No such peer: nothing to tear down or replace.
        tracing::error!(peer = %peer_ip, "session task of an unknown peer died");
        return;
    }
    let established = s.rib.peer_types.contains_key(&peer_ip);
    if established {
        // The peer did not end it, which is what `Unclean` would say of it.
        s.bmp.lost(peer_ip);
        handle_session_terminated(s, peer_ip, TerminationReason::Unclean);
    }
    let scheduled = s
        .session_restarts
        .record_death(peer_ip, std::time::Instant::now());
    tracing::error!(
        peer = %peer_ip,
        was_established = established,
        deaths_in_a_row = scheduled.deaths,
        restart_in_ms = u64::try_from(scheduled.delay.as_millis()).unwrap_or(u64::MAX),
        "session task died; torn down as a lost connection, replacement scheduled"
    );
}

/// Handles one [`SessionEvent::Established`](ironbgp_session::transport::SessionEvent::Established)
/// of a peer that is not held down. Like [`handle_session_terminated`], the only
/// handler: whether the event came first in its batch must not change what is
/// recorded (GH #105).
pub(super) fn handle_session_established(s: &mut DaemonState, peer_ip: IpAddr, info: SessionInfo) {
    s.bmp.established(peer_ip, &info);
    let progress = info.updates.as_ref().map(|u| u.progress.clone());
    s.adopt_update_queue(peer_ip, info.updates.map(|updates| updates.sender));
    s.record_open_form(peer_ip, info.without_capabilities);
    s.on_session_established(
        peer_ip,
        info.peer_bgp_id,
        info.peer_type,
        info.peer_as,
        info.hold_time,
        &info.peer_capabilities,
        info.local_addr,
    );
    crate::metrics::on_session_established(peer_ip);
    s.peer_conditions
        .established(peer_ip, progress.unwrap_or_default());
}

/// Handles one [`SessionEvent::Terminated`](ironbgp_session::transport::SessionEvent::Terminated).
///
/// This is the only handler for that event: `run_event_loop` calls it both for
/// the event that starts a batch and for events coalesced behind it, which used
/// to be two copies that drifted apart (GH #105, GH #148).
///
/// Nothing is owed to the session: it holds the capabilities for its next OPEN
/// already (see [`SessionCapabilities`](crate::daemon::capabilities::SessionCapabilities)).
pub(in crate::daemon) fn handle_session_terminated(
    s: &mut DaemonState,
    peer_ip: IpAddr,
    termination_reason: TerminationReason,
) {
    // Whatever is decided below, that connection is gone.
    s.bmp.terminated(peer_ip, &termination_reason);
    // RFC 4486 §4 bounds *consecutive* restarts after a max-prefix CEASE. A
    // session that stayed up long enough to have recovered breaks the run
    // (#737), and so does one that ended for another reason. The limit's own
    // stop, and the stop of a session held down after it, are the daemon's
    // NOTIFICATION, reported as `OperatorStop`.
    s.prefix_restarts
        .session_over(peer_ip, tokio::time::Instant::now());
    if !matches!(termination_reason, TerminationReason::OperatorStop(_))
        && !s.is_max_prefix_held(peer_ip)
    {
        s.prefix_restarts.clear(peer_ip);
    }
    // Issue #218. While a restart window is open, no session has been
    // Established since the one that opened it (`on_established` closes it), so
    // a `Terminated` now can only come from a connection that failed on the way
    // there. It ends no BGP session and must leave the retained routes and the
    // original deadline alone. RFC 4724 §4.2: "If the session does not get
    // re-established within the "Restart Time" that the peer advertised
    // previously, the Receiving Speaker MUST delete all the stale routes";
    // RFC 8538 §2: a new OPEN's parameters "apply once the session has
    // transitioned into ESTABLISHED state". The session no longer emits this
    // event before Established; this keeps the decision here as well.
    if s.gr.deadlines.contains_key(&peer_ip) && !s.rib.peer_types.contains_key(&peer_ip) {
        tracing::debug!(
            peer = %peer_ip,
            reason = ?termination_reason,
            "connection failed during the Graceful Restart window; retained routes kept"
        );
        return;
    }
    // Recorded before `on_terminated` consumes the reason.
    crate::metrics::on_session_terminated(peer_ip, &termination_reason);
    s.peer_conditions.ended(peer_ip);
    // A peer being removed stays marked until its session's `Retired`: no
    // restart window opens, and the Removed event that follows is the only
    // notification.
    let removing = s.pending_removal.contains(&peer_ip);
    s.on_terminated(peer_ip, termination_reason, !removing);
    if removing {
        s.removal_torn_down.insert(peer_ip);
    }
}

/// Stops a session that must not come back by itself
/// ([`SessionCommand::Notification`]), with a Cease of the given subcode.
pub(super) fn hold_down(subcode: CeaseError) -> SessionCommand {
    SessionCommand::Notification(NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    })
}

/// The command for a NOTIFICATION that `on_route_update` asks for, on an
/// UPDATE from `peer`'s session as the daemon knows it now.
///
/// After a maximum-prefix CEASE the session stays stopped: the daemon starts it
/// again itself if `max_prefixes_restart` is set, and otherwise only an
/// operator does. It holds whatever connection the session has by then.
///
/// Any other (an UPDATE error) reconnects by itself, and names the session it
/// is for: the daemon may be reading this UPDATE after that session has ended
/// and another is up, which must not be reset for it (issue #173). Events come
/// in order, so the queue adopted from the last `Established` is that of the
/// session the UPDATE came on. `None` if the peer has no queue: it is gone.
pub(super) fn route_reset(
    s: &DaemonState,
    peer: IpAddr,
    notification: NotificationMessage,
) -> Option<SessionCommand> {
    if is_max_prefix_cease(&notification) {
        return Some(SessionCommand::Notification(notification));
    }
    let session = UpdateSender(s.update_senders.get(&peer)?.clone());
    Some(SessionCommand::AutomaticStop {
        session,
        notification,
    })
}

/// Queues `command` for `peer`'s session, if it still has one, without waiting
/// for a session that takes none: the event loop serves every peer.
pub(super) fn send_to_session(stop_senders: &StopSenders, peer: IpAddr, command: SessionCommand) {
    let session = stop_senders.lock().unwrap().get(&peer).cloned();
    if let Some(session) = session {
        queue_commands(peer, &session, [command]);
    }
}
