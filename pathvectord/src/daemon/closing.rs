//! Which sessions the daemon has decided to end and not yet seen end.
//!
//! The daemon only asks for a session to be ended: it sends a command, and
//! `Terminated` comes back later, behind every event the session had already
//! queued. RFC 4271 §8.2.2 takes the connection out of Established with the
//! decision (it "deletes all routes associated with this connection" and
//! "drops the TCP connection"), so an UPDATE still queued from such a session
//! must be ignored.
//!
//! This is bookkeeping only: it sends nothing and touches no table. A full
//! outbound queue is not a reason to close a session (#281, see `pump`).

use std::{collections::HashSet, net::IpAddr};

/// The sessions being closed.
///
/// A session enters when the daemon commits to ending it, by
/// [`close`](Self::close) as a NOTIFICATION is returned. It leaves only through
/// [`forget`](Self::forget), when it is over.
#[derive(Debug, Default)]
pub(super) struct ClosingSessions {
    closing: HashSet<IpAddr>,
}

impl ClosingSessions {
    /// Records the decision to end `peer`'s session. The caller sends the
    /// NOTIFICATION.
    pub(super) fn close(&mut self, peer: IpAddr) {
        self.closing.insert(peer);
    }

    /// Whether `peer`'s session is being closed.
    pub(super) fn is_closing(&self, peer: IpAddr) -> bool {
        self.closing.contains(&peer)
    }

    /// `peer`'s session has ended, or a new one has replaced it.
    pub(super) fn forget(&mut self, peer: IpAddr) {
        self.closing.remove(&peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 3));

    #[test]
    fn a_closed_session_stays_closed_until_forgotten() {
        let mut sessions = ClosingSessions::default();
        assert!(!sessions.is_closing(PEER));

        sessions.close(PEER);
        sessions.close(PEER);
        assert!(sessions.is_closing(PEER));
        assert!(!sessions.is_closing(OTHER));

        sessions.forget(PEER);
        assert!(!sessions.is_closing(PEER));
    }
}
