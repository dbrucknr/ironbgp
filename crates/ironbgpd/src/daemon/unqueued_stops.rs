//! Stops the daemon has decided on but not yet put in a session's command
//! queue.
//!
//! The event loop decides a stop under the state lock and sends it after
//! releasing the lock. Anything else that commands the
//! same session under the lock in between would get its command into the
//! queue first. For `StartPeer` that is wrong: the session ignores a `Start`
//! while still Established, then takes the stop and stays down, and the
//! hold-down `StartPeer` released is gone (Codex review of #383).
//!
//! The ordering contract: a stop that leaves the session down
//! (`SessionCommand::Notification`) is registered here with [`begin`], under
//! the state lock where it is decided, and the guard is dropped only once the
//! stop is queued, or has its place in line for a full queue
//! (`session_queue.rs`). Whoever must order a command after such stops checks
//! [`is_pending`] under the state lock. When it is false, every stop decided
//! before is already queued, so a command queued now is taken after it.
//!
//! The count lives behind its own mutex so the guard can drop without the
//! state lock.
//!
//! [`begin`]: UnqueuedStops::begin
//! [`is_pending`]: UnqueuedStops::is_pending

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
pub(crate) struct UnqueuedStops(Arc<Mutex<HashMap<IpAddr, usize>>>);

impl UnqueuedStops {
    /// A stop for `peer` has been decided. Hold the guard until it is sent.
    #[must_use = "the stop counts as unqueued only while the guard lives"]
    pub(crate) fn begin(&self, peer: IpAddr) -> UnqueuedStop {
        *self.0.lock().unwrap().entry(peer).or_default() += 1;
        UnqueuedStop {
            stops: Arc::clone(&self.0),
            peer,
        }
    }

    /// Whether a stop decided for `peer` is not yet in its queue.
    pub(crate) fn is_pending(&self, peer: IpAddr) -> bool {
        self.0.lock().unwrap().contains_key(&peer)
    }
}

/// One stop being sent; see [`UnqueuedStops::begin`].
#[derive(Debug)]
pub(crate) struct UnqueuedStop {
    stops: Arc<Mutex<HashMap<IpAddr, usize>>>,
    peer: IpAddr,
}

impl Drop for UnqueuedStop {
    fn drop(&mut self) {
        let mut stops = self.stops.lock().unwrap();
        if let Some(n) = stops.get_mut(&self.peer) {
            *n -= 1;
            if *n == 0 {
                stops.remove(&self.peer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 3));

    #[test]
    fn pending_until_every_guard_is_dropped() {
        let stops = UnqueuedStops::default();
        assert!(!stops.is_pending(PEER));
        let first = stops.begin(PEER);
        let second = stops.begin(PEER);
        assert!(stops.is_pending(PEER));
        assert!(!stops.is_pending(OTHER));
        drop(first);
        assert!(stops.is_pending(PEER));
        drop(second);
        assert!(!stops.is_pending(PEER));
    }
}
