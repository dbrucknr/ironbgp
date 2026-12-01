//! Which sessions the daemon has decided to end and not yet seen end.
//!
//! The daemon only asks for a session to be ended: it sends a command, and
//! `Terminated` comes back later, behind every event the session had already
//! queued. RFC 4271 §8.2.2 takes the connection out of Established with the
//! decision (it "deletes all routes associated with this connection" and
//! "drops the TCP connection"), so an UPDATE still queued from such a session
//! must be ignored.
//!
//! This is bookkeeping only: it sends nothing and touches no table. A stall
//! does wake whoever sends the reset, since it may be recorded by something
//! other than the code that does.

use std::{collections::HashSet, net::IpAddr, sync::Arc};

use tokio::sync::Notify;

/// The sessions being closed.
///
/// A session enters when the daemon commits to ending it: [`close`](Self::close)
/// as a NOTIFICATION is returned, or [`take_stalled`](Self::take_stalled) as the
/// owed resets are handed out to be sent. It leaves only through
/// [`forget`](Self::forget), when it is over.
#[derive(Debug, Default)]
pub(super) struct ClosingSessions {
    closing: HashSet<IpAddr>,
    /// Peers whose outbound UPDATE channel overflowed and whose reset has not
    /// been taken. Private, so that it can only be taken by closing them.
    stalled: Vec<IpAddr>,
    /// See [`reset_owed`](Self::reset_owed).
    reset_owed: Arc<Notify>,
}

impl ClosingSessions {
    /// Records the decision to end `peer`'s session. The caller sends the
    /// NOTIFICATION.
    pub(super) fn close(&mut self, peer: IpAddr) {
        self.closing.insert(peer);
    }

    /// Notes that `peer`'s outbound UPDATE channel overflowed. The session is
    /// not closed until [`take_stalled`](Self::take_stalled) issues the reset.
    pub(super) fn stall(&mut self, peer: IpAddr) {
        self.stalled.push(peer);
        self.reset_owed.notify_one();
    }

    /// Notified by each [`stall`](Self::stall). It holds one permit, so a stall
    /// recorded while nothing is waiting is not missed.
    pub(super) fn reset_owed(&self) -> Arc<Notify> {
        Arc::clone(&self.reset_owed)
    }

    /// The peers to reset since the last call, each now closing. The caller
    /// sends each its reset.
    pub(super) fn take_stalled(&mut self) -> Vec<IpAddr> {
        let stalled = std::mem::take(&mut self.stalled);
        self.closing.extend(stalled.iter().copied());
        stalled
    }

    /// Whether `peer`'s session is being closed.
    pub(super) fn is_closing(&self, peer: IpAddr) -> bool {
        self.closing.contains(&peer)
    }

    /// `peer`'s session has ended, or a new one has replaced it. A reset it is
    /// still owed stays queued.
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
        assert!(sessions.take_stalled().is_empty(), "close owes no reset");

        sessions.forget(PEER);
        assert!(!sessions.is_closing(PEER));
    }

    #[test]
    fn a_stalled_session_is_closed_when_its_reset_is_taken() {
        let mut sessions = ClosingSessions::default();
        sessions.stall(PEER);
        assert!(!sessions.is_closing(PEER));

        assert_eq!(sessions.take_stalled(), vec![PEER]);
        assert!(sessions.is_closing(PEER));
        assert!(sessions.take_stalled().is_empty());
        assert!(sessions.is_closing(PEER));
    }

    /// The reset is still sent, and still closes whichever session gets it.
    #[test]
    fn forgetting_a_session_keeps_its_owed_reset() {
        let mut sessions = ClosingSessions::default();
        sessions.stall(PEER);
        sessions.forget(PEER);
        assert_eq!(sessions.take_stalled(), vec![PEER]);
        assert!(sessions.is_closing(PEER));
    }
}
