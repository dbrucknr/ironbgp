//! Whether the peer still takes what one session sends it.

use std::sync::{Arc, Mutex, PoisonError};

use tokio::time::Instant;

/// Since when a connection has had something to deliver without the peer's TCP
/// acknowledging any message of it.
///
/// The session writes it each time it asks the transport what was
/// acknowledged (ADR-067): after every write, and every two seconds while
/// anything is outstanding. So it can be that much behind, and never says that
/// a peer is silent when a look has just found an acknowledgement.
///
/// Acknowledged is not read: the peer's kernel acknowledges until its receive
/// buffer is full, whatever the BGP process does. A transport that cannot tell
/// (any but Linux TCP) never reports one.
///
/// Each connection has its own. Clones are the same one, and compare equal.
#[derive(Debug, Clone, Default)]
pub struct SendProgress(Arc<Mutex<Option<Instant>>>);

impl SendProgress {
    /// When the peer last acknowledged a message, or when the oldest one it
    /// has not was found outstanding, if that is later. `None` if everything
    /// was acknowledged.
    #[must_use]
    pub fn silent_since(&self) -> Option<Instant> {
        *self.lock()
    }

    /// What a look at `now` found: whether a message was `acknowledged` since
    /// the one before, and whether any is still `outstanding`.
    pub(crate) fn looked(&self, acknowledged: bool, outstanding: bool, now: Instant) {
        let mut since = self.lock();
        *since = match *since {
            _ if !outstanding => None,
            Some(since) if !acknowledged => Some(since),
            _ => Some(now),
        };
    }

    /// A single assignment is all that is done under the lock.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Equal to another handle on the same connection's.
impl PartialEq for SendProgress {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
