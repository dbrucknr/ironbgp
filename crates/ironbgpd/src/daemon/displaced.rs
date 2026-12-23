//! Learned routes that an originated route displaces from the kernel (#323).
//!
//! An originated route is not installed (ADR-109), so when one is selected
//! over a learned route the daemon had asked the kernel for, this host stops
//! forwarding on the learned one. That is worth telling the operator, once
//! per displacement: a counter, and a rate-limited log line that names the
//! prefix and the peer.
//!
//! A best-path change does not say what was best before. [`AskedFor`] keeps
//! that for originated prefixes only, so it is bounded by the originated
//! routes, and is empty without a FIB port.
//!
//! What is counted is the daemon's request to remove the route. Whether the
//! kernel did it is `ironbgpd_bgp_fib_write_failures_total`'s to say.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Instant;

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_rib::{LocRib, PeerId, best_path::next_hop_resolves};
use ironbgp_types::{AfiSafi, IpAddress, Nlri};

use super::family_gate::{DiscardLog, FamilyLabel, LogLine, SUMMARY_INTERVAL};

/// For each originated prefix whose kernel route the daemon last asked to be a
/// learned one: the peer that sent it.
#[derive(Debug)]
pub(super) struct AskedFor<A: IpAddress>(HashMap<Nlri<A>, PeerId>);

impl<A: IpAddress> Default for AskedFor<A> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<A: IpAddress> AskedFor<A> {
    /// The kernel was asked for the learned route that is best for `nlri`.
    pub(super) fn learned(&mut self, nlri: Nlri<A>, loc_rib: &LocRib<A>) {
        if let Some(peer) = loc_rib.best_peer(&nlri) {
            self.0.insert(nlri, peer);
        }
    }

    /// The kernel was asked for something else, or `nlri` is no longer
    /// originated.
    pub(super) fn clear(&mut self, nlri: &Nlri<A>) {
        self.0.remove(nlri);
    }

    /// An originated route is now best for `nlri`. The peer whose route it
    /// displaced, if the kernel had been asked for one that could still be
    /// used: one its peer withdrew, or whose next hop no longer resolves, went
    /// by itself.
    pub(super) fn originated(
        &mut self,
        nlri: &Nlri<A>,
        loc_rib: &LocRib<A>,
        oracle: &dyn NextHopOracle,
    ) -> Option<PeerId> {
        let peer = self.0.remove(nlri)?;
        let route = loc_rib.candidate_of(nlri, peer)?;
        next_hop_resolves(route, oracle).then_some(peer)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

/// What displacements need between calls.
#[derive(Debug, Default)]
pub(crate) struct Displacements {
    pub(super) v4: AskedFor<Ipv4Addr>,
    pub(super) v6: AskedFor<Ipv6Addr>,
    log: DiscardLog,
}

impl Displacements {
    /// Forgets `peer`'s log state, as at the start of a session.
    pub(super) fn forget(&mut self, peer: IpAddr) {
        self.log.forget(peer);
    }

    /// Counts and logs `displaced`: prefixes of `family`, each with the peer
    /// whose route the kernel was asked to remove.
    pub(super) fn report<A: IpAddress>(
        &mut self,
        family: AfiSafi,
        displaced: &[(Nlri<A>, PeerId)],
        now: Instant,
    ) {
        for (nlri, peer) in displaced {
            crate::metrics::on_fib_displacement_requested(if family == AfiSafi::IPV6_UNICAST {
                "ipv6"
            } else {
                "ipv4"
            });
            match self.log.count(peer.ip(), FamilyLabel::of(family), 1, now) {
                LogLine::First => tracing::warn!(
                    prefix = %nlri,
                    peer = %peer.ip(),
                    "an originated route displaced this peer's route: asking the kernel to \
                     remove it, and not installing the originated one (ADR-109). This host \
                     now forwards to the prefix only by a route of its own; further ones of \
                     this peer and family are summarised at most every {}s",
                    SUMMARY_INTERVAL.as_secs()
                ),
                LogLine::Summary { prefixes, .. } => tracing::warn!(
                    last_prefix = %nlri,
                    peer = %peer.ip(),
                    prefixes,
                    "originated routes displaced more of this peer's routes from the kernel \
                     (ADR-109)"
                ),
                LogLine::Quiet => {}
            }
        }
    }
}
