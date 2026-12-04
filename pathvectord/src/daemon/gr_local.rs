// daemon/gr_local.rs — RFC 4724 rules for the Graceful Restart bits our own
// OPENs carry.
//
// Pure: no I/O and no daemon state. `gr_rules.rs` is the other direction, the
// capability a peer sends.

use std::collections::HashSet;
use std::net::IpAddr;

pub(crate) use crate::planned_restart::PreviousStop;

/// RFC 4724 §3: the Restart State ("R") bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartState {
    /// "the BGP speaker has restarted": R is set.
    Restarted,
    /// R is clear.
    NotRestarted,
}

/// RFC 4724 §3: the Forwarding State ("F") bit, "whether the forwarding state
/// for routes that were advertised with the given AFI and SAFI has indeed been
/// preserved during the previous BGP restart".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardingState {
    /// F is set: the peer keeps the routes it retained for us until our
    /// End-of-RIB.
    Preserved,
    /// F is clear: the peer removes them at once (§4.2).
    NotPreserved,
}

/// Whether this process has had an Established session with a peer.
///
/// It separates a peer that may still hold routes an earlier process sent from
/// one whose retained routes, if any, this process sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionHistory {
    NeverEstablished,
    EstablishedSinceStart,
}

/// The R and F bits of one OPEN. F is the same for every family listed:
/// nothing pathvectord does keeps one family's routes and not the other's.
///
/// A value comes from [`for_open`](Self::for_open) or
/// [`RE_ESTABLISHING`](Self::RE_ESTABLISHING).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalRestartBits {
    restart: RestartState,
    forwarding: ForwardingState,
}

impl LocalRestartBits {
    /// For a session with a peer this process has already had one with.
    ///
    /// The process has kept running since, and with it the kernel routes, so
    /// forwarding state is preserved (RFC 8538 §4: speakers SHOULD set F once
    /// re-established). It has not restarted since that session, so R is clear
    /// (RFC 4724 §4.2).
    pub(super) const RE_ESTABLISHING: Self = Self {
        restart: RestartState::NotRestarted,
        forwarding: ForwardingState::Preserved,
    };

    /// For a session with a peer of the given history. `restart` says whether
    /// the process counts itself as restarted, which matters only until the
    /// first Established session. `first_open` is the F bit until then:
    /// [`ForwardingState::NotPreserved`] unless [`first_open_forwarding`]
    /// allowed it.
    ///
    /// By default F is clear until then, whatever `restart` says: startup
    /// removes the kernel routes a previous run installed, so RFC 4724 §4.1
    /// does not allow F ("can be set only if the forwarding state has indeed
    /// been preserved for that address family during the restart"). A clear F
    /// bit is also right where there was no previous run, as the peer then
    /// retains nothing.
    pub(super) fn for_open(
        history: SessionHistory,
        restart: RestartState,
        first_open: ForwardingState,
    ) -> Self {
        match history {
            SessionHistory::NeverEstablished => Self {
                restart,
                forwarding: first_open,
            },
            SessionHistory::EstablishedSinceStart => Self::RE_ESTABLISHING,
        }
    }

    pub(super) fn restart(self) -> RestartState {
        self.restart
    }

    pub(super) fn forwarding(self) -> ForwardingState {
        self.forwarding
    }
}

/// The F bit of each OPEN before the first Established session with a peer.
///
/// Set only when the operator allowed it (`forwarding_state_after_restart`,
/// which validation refuses unless `fib_install = false` and
/// `shutdown_mode = "retain"`) **and** the previous process stopped for a
/// planned restart. RFC 4724 §4.1: "Unless allowed via configuration, the
/// "Forwarding State" bit for an address family in the capability can be set
/// only if the forwarding state has indeed been preserved", and "If one wants
/// to apply graceful restart only when the restart is planned (as opposed to
/// both planned and unplanned restart), then one way to accomplish this would
/// be to set the Forwarding State bit to 1 after a planned restart, and to 0
/// in all other cases." ADR-027.
pub(super) fn first_open_forwarding(allowed: bool, previous: PreviousStop) -> ForwardingState {
    match (allowed, previous) {
        (true, PreviousStop::Planned) => ForwardingState::Preserved,
        _ => ForwardingState::NotPreserved,
    }
}

/// The peers this process has had an Established session with.
///
/// Entries outlive `RemovePeer`: adding the peer again, as when rotating its
/// TCP MD5 key, does not restart the process.
#[derive(Debug, Default)]
pub(super) struct EstablishedPeers(HashSet<IpAddr>);

impl EstablishedPeers {
    pub(super) fn record(&mut self, peer: IpAddr) {
        self.0.insert(peer);
    }

    pub(super) fn history(&self, peer: IpAddr) -> SessionHistory {
        if self.0.contains(&peer) {
            SessionHistory::EstablishedSinceStart
        } else {
            SessionHistory::NeverEstablished
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_preserved_before_the_first_established_session() {
        for restart in [RestartState::Restarted, RestartState::NotRestarted] {
            let bits = LocalRestartBits::for_open(
                SessionHistory::NeverEstablished,
                restart,
                ForwardingState::NotPreserved,
            );
            assert_eq!(bits.forwarding(), ForwardingState::NotPreserved);
            assert_eq!(bits.restart(), restart);
        }
    }

    #[test]
    fn after_an_established_session_state_is_preserved_and_not_restarted() {
        for restart in [RestartState::Restarted, RestartState::NotRestarted] {
            for first_open in [ForwardingState::Preserved, ForwardingState::NotPreserved] {
                let bits = LocalRestartBits::for_open(
                    SessionHistory::EstablishedSinceStart,
                    restart,
                    first_open,
                );
                assert_eq!(bits.forwarding(), ForwardingState::Preserved);
                assert_eq!(bits.restart(), RestartState::NotRestarted);
            }
        }
    }

    /// ADR-027: the configured first-open F bit reaches the OPEN before the
    /// first Established session, and `restart` still governs only R.
    #[test]
    fn a_planned_restart_with_the_setting_claims_preserved_forwarding_on_the_first_open() {
        for restart in [RestartState::Restarted, RestartState::NotRestarted] {
            let bits = LocalRestartBits::for_open(
                SessionHistory::NeverEstablished,
                restart,
                ForwardingState::Preserved,
            );
            assert_eq!(bits.forwarding(), ForwardingState::Preserved);
            assert_eq!(bits.restart(), restart);
        }
    }

    /// RFC 4724 §4.1: F after a planned restart "and to 0 in all other
    /// cases"; and without the operator's configuration, never.
    #[test]
    fn first_open_forwarding_needs_both_the_setting_and_a_planned_restart() {
        use PreviousStop::{Planned, Unknown};
        for (allowed, previous, expected) in [
            (true, Planned, ForwardingState::Preserved),
            (true, Unknown, ForwardingState::NotPreserved),
            (false, Planned, ForwardingState::NotPreserved),
            (false, Unknown, ForwardingState::NotPreserved),
        ] {
            assert_eq!(
                first_open_forwarding(allowed, previous),
                expected,
                "allowed = {allowed}, previous = {previous:?}"
            );
        }
    }

    #[test]
    fn history_is_per_peer_and_starts_empty() {
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let b: IpAddr = "2001:db8::1".parse().unwrap();
        let mut peers = EstablishedPeers::default();
        assert_eq!(peers.history(a), SessionHistory::NeverEstablished);
        peers.record(a);
        assert_eq!(peers.history(a), SessionHistory::EstablishedSinceStart);
        assert_eq!(peers.history(b), SessionHistory::NeverEstablished);
    }
}
