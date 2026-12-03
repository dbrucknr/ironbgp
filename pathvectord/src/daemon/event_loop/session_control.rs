//! The outbound side of the event loop: the commands it sends to sessions,
//! and the teardown handling that decides what is owed to them.

use std::net::IpAddr;

use pathvector_session::{
    message::{CeaseError, NotificationError, NotificationMessage},
    transport::{SessionCommand, TerminationReason},
};

use super::StopSenders;
use crate::daemon::{DaemonState, max_prefix_cease::is_max_prefix_cease};
use crate::proto;

/// Handles one [`SessionEvent::Retired`](pathvector_session::transport::SessionEvent::Retired):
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
        // The session task died by itself, and this was the last event from it.
        // Without a sender, `RemovePeer` knows to complete the removal itself.
        stop_senders.lock().unwrap().remove(&peer_ip);
        // Reported, not restarted (GH #223).
        tracing::error!(peer = %peer_ip, "session task died; the peer needs RemovePeer");
        s.record_dead_session(peer_ip);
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
    // Each teardown walks the whole Loc-RIB, so skip it if `Terminated` has
    // done it and no later session has been Established since.
    let torn_down =
        s.removal_torn_down.remove(&peer_ip) && !s.rib.peer_types.contains_key(&peer_ip);
    if !torn_down {
        // For a session that had no `Terminated` to report, such as one that
        // was between sessions with routes retained.  Suppress the
        // intermediate Changed(None) broadcast — the explicit Removed event
        // below is the authoritative notification.
        s.on_terminated(peer_ip, TerminationReason::OperatorStop, false);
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
        });
    }
}

/// Handles one [`SessionEvent::Terminated`](pathvector_session::transport::SessionEvent::Terminated).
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
    // RFC 4486 §4 bounds *consecutive* restarts after a max-prefix CEASE. A
    // session that ended for another reason breaks the run. The limit's own
    // stop, and the stop of a session held down after it, are the daemon's
    // NOTIFICATION, reported as `OperatorStop`.
    if termination_reason != TerminationReason::OperatorStop && !s.is_max_prefix_held(peer_ip) {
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

/// The command for a NOTIFICATION that `on_route_update` asks for.
///
/// After a maximum-prefix CEASE the session stays stopped: the daemon starts it
/// again itself if `max_prefixes_restart` is set, and otherwise only an
/// operator does. Any other (an UPDATE error) reconnects by itself.
pub(super) fn route_reset(notification: NotificationMessage) -> SessionCommand {
    if is_max_prefix_cease(&notification) {
        SessionCommand::Notification(notification)
    } else {
        SessionCommand::AutomaticStop(notification)
    }
}

/// A reset of a session that should come back by itself
/// ([`SessionCommand::AutomaticStop`]), with a Cease of the given subcode.
pub(super) fn automatic_stop(subcode: CeaseError) -> SessionCommand {
    SessionCommand::AutomaticStop(NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    })
}

/// Sends `command` to `peer`'s session, if it still has one.
///
/// The stop-sender lock is released before the send is awaited.
pub(super) async fn send_to_session(
    stop_senders: &StopSenders,
    peer: IpAddr,
    command: SessionCommand,
) {
    let session = stop_senders.lock().unwrap().get(&peer).cloned();
    if let Some(session) = session {
        let _ = session.send(command).await;
    }
}
