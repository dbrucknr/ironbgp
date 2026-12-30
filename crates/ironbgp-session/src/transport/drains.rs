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
//! discarded, until the peer ends its side, the read fails, or the drain's
//! deadline passes: [`CLOSE_FLUSH_TIMEOUT`](super::schedule::CLOSE_FLUSH_TIMEOUT)
//! from the close, writing included, unless its owner holds every drain to
//! a deadline of its own ([`CloseDrains::hold_until`], ADR-075).
//!
//! That drain outlives the session task, and is owned by the [`CloseDrains`]
//! in its [`SessionConfig`](super::SessionConfig): a caller that is about to
//! end the process waits on it, within its own deadline, for every drain at
//! once (ADR-058).

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use tokio::{sync::watch, time::Instant};
use tokio_util::task::TaskTracker;

use super::link::{BgpReader, BgpTransport, Link, ready_now};

/// Owns the connections retired sessions are still closing.
///
/// Clones share their drains. Every drain ends by itself, by the session's
/// close deadline or the held one ([`Self::hold_until`]) at the latest, so one nobody waits on is not leaked; a
/// drain whose task is cancelled (its runtime shutting down) also ends, and
/// closes its connection.
///
/// Waiting is for a caller that must not end the process while a peer may
/// still be reading the NOTIFICATION: [`Self::wait`] resolves once no drain is
/// left, [`Self::in_progress`] says how many are, and [`Self::expired`] how
/// many have run out of time. Such a caller can also hold every drain, those
/// already running and those still to start, to its own deadline
/// ([`Self::hold_until`]).
#[derive(Debug, Clone)]
pub struct CloseDrains {
    tracker: TaskTracker,
    /// The deadline every drain keeps to instead of its own, once set.
    hold: Arc<watch::Sender<Option<Instant>>>,
    expired: Arc<AtomicUsize>,
    /// [`Self::expired`] when the hold was last set.
    expired_at_hold: Arc<AtomicUsize>,
}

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
        Self {
            tracker,
            hold: Arc::new(watch::Sender::new(None)),
            expired: Arc::new(AtomicUsize::new(0)),
            expired_at_hold: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// How many connections are still being drained.
    #[must_use]
    pub fn in_progress(&self) -> usize {
        self.tracker.len()
    }

    /// How many drains have run out of time since these were made: the peer
    /// had not ended its side by the drain's deadline, so the connection was
    /// closed without confirming that the NOTIFICATION was read.
    #[must_use]
    pub fn expired(&self) -> usize {
        self.expired.load(Ordering::SeqCst)
    }

    /// How many drains have run out of time since [`Self::hold_until`] was
    /// last called (since these were made, if it never was).
    #[must_use]
    pub fn expired_since_hold(&self) -> usize {
        self.expired()
            .saturating_sub(self.expired_at_hold.load(Ordering::SeqCst))
    }

    /// Resolves once no connection is being drained. A drain started after
    /// that is waited for by the next call.
    pub async fn wait(&self) {
        self.tracker.wait().await;
    }

    /// From now on every drain, running or still to start, ends by `until`
    /// instead of its own deadline, earlier or later. For a caller that will
    /// end the process at `until` and wants every peer given until then to
    /// end its side (ADR-075). A later call replaces the hold.
    pub fn hold_until(&self, until: Instant) {
        self.expired_at_hold.store(self.expired(), Ordering::SeqCst);
        self.hold.send_replace(Some(until));
    }

    /// Drain `link` in a task of its own, until `deadline`, or until the
    /// held deadline if there is one.
    pub(super) fn spawn<T: BgpTransport>(
        &self,
        link: Link<T>,
        peer: SocketAddr,
        deadline: Instant,
    ) {
        let hold = self.hold.subscribe();
        let expired = Expiry {
            total: Arc::clone(&self.expired),
            // Looked up now, before the session is reported Retired. Looked up
            // when the drain expires, it could be the counter of a peer that
            // was removed and added again meanwhile (#243).
            of_peer: metrics::counter!(
                "ironbgp_session_close_drain_expired_total",
                "peer" => peer.ip().to_string()
            ),
        };
        self.tracker
            .spawn(drain(link, peer, deadline, hold, expired));
    }
}

/// What counts a drain that ran out of time.
struct Expiry {
    /// [`CloseDrains::expired`].
    total: Arc<AtomicUsize>,
    of_peer: metrics::Counter,
}

/// Reads and discards what the peer still sends on a connection whose sending
/// direction has ended, until the peer ends its own or the deadline passes
/// (`hold`'s if set, else `own`), then drops the connection.
async fn drain<T: BgpTransport>(
    mut link: Link<T>,
    peer: SocketAddr,
    own: Instant,
    mut hold: watch::Receiver<Option<Instant>>,
    expired: Expiry,
) {
    let ended = {
        let reading = link.reader.discard_until_closed();
        tokio::pin!(reading);
        loop {
            let deadline = hold.borrow_and_update().unwrap_or(own);
            tokio::select! {
                () = &mut reading => break true,
                () = tokio::time::sleep_until(deadline) => break false,
                Ok(()) = hold.changed() => {}
            }
        }
    };
    if !ended {
        // What arrived since the last read is read too: closed with it
        // unread, the connection would be reset at once (RFC 9293 §3.6.1,
        // SHLD-3), and what the kernel has not yet sent, the NOTIFICATION
        // among it, discarded. Closed with nothing unread, the kernel goes on
        // sending it, and only data the peer sends after the close resets
        // the connection. If that read finds the peer's end, it did end in
        // time.
        if ready_now(link.reader.discard_until_closed()).is_some() {
            return;
        }
        expired.total.fetch_add(1, Ordering::SeqCst);
        tracing::warn!(
            peer = %peer,
            "close drain expired, NOTIFICATION delivery not confirmed: the peer did not end \
             the connection within the close deadline, so it is closed unconfirmed, and \
             whatever the peer sends after the close has it reset"
        );
        expired.of_peer.increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract of [`CloseDrains::expired_since_hold`]: drains that ran
    /// out "since [`CloseDrains::hold_until`] was last called (since these
    /// were made, if it never was)". The daemon's stop counts unconfirmed
    /// peers by it (ADR-075), so expiries before the hold must not count
    /// and expiries after it must. Expiries are counted directly here; the
    /// drains that cause them are driven in `tests/close_drain_no_reset.rs`.
    #[test]
    fn expiries_are_counted_from_the_last_hold() {
        let drains = CloseDrains::new();
        assert_eq!(drains.expired_since_hold(), 0);
        drains.expired.fetch_add(2, Ordering::SeqCst);
        assert_eq!(drains.expired_since_hold(), 2, "no hold yet: since made");

        let until = Instant::now();
        drains.hold_until(until);
        assert_eq!(*drains.hold.borrow(), Some(until), "the hold is set");
        assert_eq!(drains.expired_since_hold(), 0, "earlier expiries excluded");
        drains.expired.fetch_add(1, Ordering::SeqCst);
        assert_eq!(drains.expired_since_hold(), 1);
        assert_eq!(drains.expired(), 3, "the total still counts every one");

        drains.hold_until(until);
        assert_eq!(drains.expired_since_hold(), 0, "a later hold restarts it");
    }
}
