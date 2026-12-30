//! The driving port: what a management adapter may ask the daemon to do.

use std::{fmt, net::IpAddr};

use ironbgp_session::transport::listener::ListenerKeyError;
use tokio::sync::oneshot;

use super::startup_gate::ReplayOutcome;
use crate::{config, persistence::StoreError};

/// Commands sent from the gRPC layer to the command processor: dynamic peer
/// management and the release of held sessions.
///
/// The event loop owns all session handles and routing state; gRPC handlers send
/// commands rather than mutating state directly, which keeps the generics out of
/// the gRPC layer and avoids locking concerns.
pub(crate) enum DaemonCommand {
    /// Add a new peer at runtime.  The event loop spawns a session, registers
    /// all per-peer RIB/policy state, and updates the BGP listener map.
    ///
    /// Answered once the peer is saved (if its address is one the sidecar
    /// keeps) and added, or with why nothing was added. A caller that has gone
    /// changes nothing: the command is carried out all the same. A reply
    /// dropped unanswered means the processor ended first.
    AddPeer(
        config::PeerConfig,
        oneshot::Sender<Result<(), AddPeerError>>,
    ),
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

/// Why `AddPeer` added nothing: no session, no routing state, no TCP MD5 key
/// on the listener and nothing in the sidecar. The peer may be added again
/// once the cause is gone.
#[derive(Debug)]
pub(crate) enum AddPeerError {
    /// A `RemovePeer` for the address has not finished.
    Removing,
    /// The peer's TCP MD5 key could not be put on the BGP listener.
    Md5Key(ListenerKeyError),
    /// The peer could not be saved, so a restart would have lost it.
    NotSaved(StoreError),
}

impl fmt::Display for AddPeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Removing => f.write_str(
                "its removal is in progress; \
                 retry add_peer after the peer disappears from list_peers",
            ),
            Self::Md5Key(e) => write!(
                f,
                "its TCP MD5 key cannot be installed on the BGP listener: {}",
                e.refusal()
            ),
            Self::NotSaved(e) => {
                write!(f, "it could not be saved; dynamic peer sidecar: {e}")
            }
        }
    }
}

impl std::error::Error for AddPeerError {}

#[cfg(test)]
impl DaemonCommand {
    /// `AddPeer` from a caller that does not wait for the answer.
    pub(crate) fn add_peer(peer: config::PeerConfig) -> Self {
        Self::AddPeer(peer, oneshot::channel().0)
    }
}

/// A command processor that accepts every `AddPeer` at once and applies
/// nothing, for tests of what the RPCs send. An `AddPeer` can be read from the
/// receiver by the time its RPC has returned; other commands once a `Quiesce`
/// sent after them is answered (it is not recorded and ends nothing here).
#[cfg(test)]
pub(crate) fn accepting_processor() -> (
    tokio::sync::mpsc::Sender<DaemonCommand>,
    tokio::sync::mpsc::UnboundedReceiver<DaemonCommand>,
) {
    let (commands, mut received) = tokio::sync::mpsc::channel(64);
    let (record, recorded) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(command) = received.recv().await {
            match command {
                DaemonCommand::AddPeer(peer, reply) => {
                    let _ = record.send(DaemonCommand::add_peer(peer));
                    let _ = reply.send(Ok(()));
                }
                DaemonCommand::Quiesce(reply) => {
                    let _ = reply.send(());
                }
                other => {
                    let _ = record.send(other);
                }
            }
        }
    });
    (commands, recorded)
}
