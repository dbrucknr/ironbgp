//! The last phase of closing a retired session's connection, and its owner.
//!
//! A session that retires ([`SessionCommand::Retire`](super::SessionCommand::Retire))
//! ends logically at once: it writes its NOTIFICATION, ends its sending
//! direction, reports [`SessionEvent::Retired`](super::SessionEvent::Retired)
//! and takes no more commands. Its connection is not closed yet. RFC 9293
//! §3.6.1 lets the peer go on sending on a half-closed connection, and a
//! connection closed with received data unread is reset (RFC 9293 §3.6.1,
//! RFC 1122 §4.2.2.13), which discards what the kernel had not yet sent: the
//! NOTIFICATION among it. So the connection is read, and what arrives
//! discarded, until the peer ends its side, the read fails, or the close
//! deadline passes ([`CLOSE_FLUSH_TIMEOUT`](super::schedule::CLOSE_FLUSH_TIMEOUT)
//! from the close, writing included).
//!
//! That drain outlives the session task, and is owned by the [`CloseDrains`]
//! in its [`SessionConfig`](super::SessionConfig): a caller that is about to
//! end the process waits on it, within its own deadline, for every drain at
//! once (ADR-058).

use std::net::SocketAddr;

use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use super::link::{BgpReader, BgpTransport, Link};

/// Owns the connections retired sessions are still closing.
///
/// Clones share their drains. Every drain ends by itself, by the session's
/// close deadline at the latest, so one nobody waits on is not leaked; a
/// drain whose task is cancelled (its runtime shutting down) also ends, and
/// closes its connection.
///
/// Waiting is for a caller that must not end the process while a peer may
/// still be reading the NOTIFICATION: [`Self::wait`] resolves once no drain is
/// left, and [`Self::in_progress`] says how many are.
#[derive(Debug, Clone)]
pub struct CloseDrains(TaskTracker);

impl Default for CloseDrains {
    fn default() -> Self {
        Self::new()
    }
}

impl CloseDrains {
    /// No drains yet.
    #[must_use]
    pub fn new() -> Self {
        let tracker = TaskTracker::new();
        // A closed tracker still takes tasks; closing it only lets `wait`
        // resolve whenever it is empty.
        tracker.close();
        Self(tracker)
    }

    /// How many connections are still being drained.
    #[must_use]
    pub fn in_progress(&self) -> usize {
        self.0.len()
    }

    /// Resolves once no connection is being drained. A drain started after
    /// that is waited for by the next call.
    pub async fn wait(&self) {
        self.0.wait().await;
    }

    /// Drain `link` in a task of its own, until `deadline`.
    pub(super) fn spawn<T: BgpTransport>(
        &self,
        link: Link<T>,
        peer: SocketAddr,
        deadline: Instant,
    ) {
        self.0.spawn(drain(link, peer, deadline));
    }
}

/// Reads and discards what the peer still sends on a connection whose sending
/// direction has ended, until the peer ends its own or `deadline` passes, then
/// drops the connection.
async fn drain<T: BgpTransport>(mut link: Link<T>, peer: SocketAddr, deadline: Instant) {
    if tokio::time::timeout_at(deadline, link.reader.discard_until_closed())
        .await
        .is_err()
    {
        tracing::warn!(
            peer = %peer,
            "close drain expired, NOTIFICATION delivery not confirmed: the peer did not end \
             the connection within the close deadline, so it is closed with its data unread \
             and may be reset"
        );
        metrics::counter!(
            "pathvector_session_close_drain_expired_total",
            "peer" => peer.ip().to_string()
        )
        .increment(1);
    }
}
