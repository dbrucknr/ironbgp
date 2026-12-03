//! The driving port: what a management adapter may ask the daemon to do.

use std::net::IpAddr;

use tokio::sync::oneshot;

use super::startup_gate::ReplayOutcome;
use crate::config;

/// Commands sent from the gRPC layer to the command processor: dynamic peer
/// management and the release of held sessions.
///
/// The event loop owns all session handles and routing state; gRPC handlers send
/// commands rather than mutating state directly, which keeps the generics out of
/// the gRPC layer and avoids locking concerns.
pub(crate) enum DaemonCommand {
    /// Add a new peer at runtime.  The event loop spawns a session, registers
    /// all per-peer RIB/policy state, and updates the BGP listener map.
    AddPeer(config::PeerConfig),
    /// Remove an existing peer at runtime.  The event loop sends a Cease
    /// NOTIFICATION, withdraws all received routes, and cleans up all state.
    RemovePeer(IpAddr),
    /// The controller has replayed: start the sessions `replay_timeout` is
    /// holding. Queued behind earlier peer changes, so those are applied
    /// first.
    CompleteReplay(oneshot::Sender<ReplayOutcome>),
    /// The daemon is shutting down: finish the command in hand, say so, and
    /// take no more. Queued behind earlier commands, so none is half applied
    /// when the answer arrives.
    Quiesce(oneshot::Sender<()>),
}
