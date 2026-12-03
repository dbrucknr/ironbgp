// daemon/start_peer.rs — `StartPeer`: an operator starts a peer's session that
// is held down, keeping the peer's settings.
//
// RFC 4486 §4: once the bound on consecutive automatic retries is reached,
// "the implementation would stop re-trying any BGP connections until some
// administrative intervention". This is that intervention. It is RFC 4271
// §8.1.2 `ManualStart` (Event 1) for the session, which also lifts the
// session's own bound (see `pathvector_session::fsm::IdleHoldPolicy`), and it
// releases a maximum-prefix hold-down, timed or not, along with its count of
// restarts.

use std::net::IpAddr;

use pathvector_session::transport::SessionCommand;
use tokio::sync::mpsc::{self, error::TrySendError};

use super::DaemonState;

/// Why a peer was not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartPeerError {
    /// No such peer.
    NotConfigured,
    /// `RemovePeer` is taking it away.
    Removing,
    /// The daemon holds every session until `CompleteReplay` (or its timeout).
    StartupHeld,
    /// The peer has no running session task (GH #223: it needs `RemovePeer`).
    NoSession,
    /// The session's command queue is full; nothing was changed.
    Busy,
}

impl DaemonState {
    /// Starts `peer`'s session, if it is held down or stopped, and releases a
    /// maximum-prefix hold-down. `session` is the peer's command sender.
    ///
    /// The start is sent while `self` is locked, so no `RemovePeer` can come
    /// between the checks and the command, and the hold-down is released in
    /// the same step: an `Established` the start leads to cannot be handled
    /// before it.
    pub(crate) fn start_peer(
        &mut self,
        peer: IpAddr,
        session: Option<&mpsc::Sender<SessionCommand>>,
    ) -> Result<(), StartPeerError> {
        if !self.adj_ribs_in.contains_key(&peer) {
            return Err(StartPeerError::NotConfigured);
        }
        if self.pending_removal.contains(&peer) {
            return Err(StartPeerError::Removing);
        }
        if self.startup_gate.is_holding() {
            return Err(StartPeerError::StartupHeld);
        }
        let session = session.ok_or(StartPeerError::NoSession)?;
        match session.try_send(SessionCommand::Start) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(StartPeerError::Busy),
            Err(TrySendError::Closed(_)) => return Err(StartPeerError::NoSession),
        }
        let released =
            self.max_prefix_latched.remove(&peer) | self.max_prefix_idle.remove(&peer).is_some();
        self.prefix_restarts.clear(peer);
        tracing::info!(
            %peer,
            released_max_prefix_hold = released,
            "StartPeer: session started"
        );
        Ok(())
    }
}
