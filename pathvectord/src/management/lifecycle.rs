//! Whether the management API still accepts changes.
//!
//! Shared between the server's request gate and the shutdown sequence, which
//! closes it first (`shutdown::coordinator`). It never reopens: a daemon that
//! has been asked to stop does not go back to taking changes.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::shutdown::coordinator::Management;

/// Open until the daemon is asked to stop.
#[derive(Clone, Debug, Default)]
pub(crate) struct Lifecycle(Arc<AtomicBool>);

impl Lifecycle {
    /// Whether a request that changes state is refused.
    pub(crate) fn refuses_changes(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Management for Lifecycle {
    fn refuse_mutations(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_closes_for_every_handle_and_stays_closed() {
        let lifecycle = Lifecycle::default();
        let held_by_the_server = lifecycle.clone();
        assert!(!held_by_the_server.refuses_changes());
        lifecycle.refuse_mutations();
        assert!(held_by_the_server.refuses_changes());
        lifecycle.refuse_mutations();
        assert!(held_by_the_server.refuses_changes());
    }
}
