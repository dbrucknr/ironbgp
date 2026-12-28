//! How many of a session's UPDATEs its writer has written to the connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::Notify;

/// How many UPDATEs of one session have been written to its connection in
/// full, End-of-RIB included: what RFC 8671 §5.1 calls "actually transmitted
/// to the peer", as far as this side can tell (ADR-121).
///
/// An UPDATE counts once the connection has taken its last octet. One that is
/// queued, or written in part, does not, and no other message ever does.
/// Taken by the connection is not received by the peer: what the kernel still
/// holds is lost if the connection is reset.
///
/// **Which UPDATEs.** The session writes UPDATEs in the order its queue
/// ([`SessionUpdates::sender`](super::SessionUpdates::sender)) accepted them,
/// one message for each. It leaves none out: what it discards when it ends is
/// always the newest. So a count of `n` means the first `n` UPDATEs the queue
/// accepted. The caller numbers them from 1, one for each send that succeeded;
/// if several tasks send, it must fix their order itself.
///
/// **One session.** Each Established session has its own count, from 0. The
/// count of a session that has ended is never carried on by the next one. It
/// can still rise a little after
/// [`Terminated`](crate::transport::SessionEvent::Terminated), while the
/// closing connection writes what it holds.
///
/// **Reading it.** The count only grows, so the latest value is all there is
/// to know: nothing queues, and the session never waits for a reader. After a
/// wake-up ([`Self::changed`]) there is no other until [`Self::read`].
///
/// Clones are the same count, and compare equal. It is meant for one reader:
/// a wake-up goes to one waiter, and any clone's `read` counts as the read.
#[derive(Debug, Clone, Default)]
pub struct UpdatesWritten(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    count: AtomicU64,
    /// Whether `count` has grown since it was last read.
    unread: AtomicBool,
    wake: Notify,
}

impl UpdatesWritten {
    /// The number of UPDATEs written in full so far.
    #[must_use]
    pub fn read(&self) -> u64 {
        // `unread` first. The writer adds and then sets `unread`, so an
        // addition this load misses finds `unread` cleared, and wakes.
        self.0.unread.swap(false, Ordering::AcqRel);
        self.0.count.load(Ordering::Relaxed)
    }

    /// Waits until the count has grown since the last [`Self::read`], or
    /// since the session began. Resolves at most once for each `read`.
    ///
    /// Cancel safe: a wake-up that a dropped future had received goes to the
    /// next call. It does not resolve because the session has ended; the
    /// session's queue does
    /// ([`Sender::closed`](tokio::sync::mpsc::Sender::closed)).
    pub async fn changed(&self) {
        loop {
            self.0.wake.notified().await;
            // Not if a `read` has already seen what this wake-up was for.
            if self.0.unread.load(Ordering::Acquire) {
                return;
            }
        }
    }

    /// Counts `updates` more. Never waits for a reader.
    pub(crate) fn add(&self, updates: u64) {
        self.0.count.fetch_add(updates, Ordering::Relaxed);
        // Release: whoever sees `unread` set sees the addition too.
        if !self.0.unread.swap(true, Ordering::AcqRel) {
            self.0.wake.notify_one();
        }
    }
}

/// Equal to another handle on the same session's count.
impl PartialEq for UpdatesWritten {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
