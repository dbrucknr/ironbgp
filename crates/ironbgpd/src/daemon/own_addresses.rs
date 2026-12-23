// daemon/own_addresses.rs — received routes whose next hop is this host (#318).
//
// RFC 4271 §6.3: the NEXT_HOP "MUST NOT be the IP address of the receiving
// speaker"; otherwise "the route SHOULD be ignored". A speaker has more
// addresses than the one on the session, and they come and go while routes
// that name them are held. `IngressGate` gives the verdict from the addresses
// kept here; when they change, the routes whose verdict changed are imported
// again from the Adj-RIB-In, which keeps ineligible routes for this.
//
// Only received routes: one originated here is normally advertised with an
// address of this host, and only installing it is ruled out (§5.1.3), which
// `crate::fib` sees to for both.
use std::collections::BTreeSet;

use ironbgp_sys::fib::OwnAddresses;

use super::deferral::Phase;
use super::fib::{FIB_RECOMPUTE_PREFIXES, FIB_RECOMPUTE_TIME};
use super::import::{ImportDecision, ImportEffect};
#[allow(clippy::wildcard_imports)]
use super::*;

/// The host's addresses as last read, and the routes a change of them left to
/// import again.
#[derive(Default)]
pub(crate) struct OwnAddressWatch {
    current: Arc<OwnAddresses>,
    /// `None` where the host's addresses are not known (not Linux).
    read: Option<Box<dyn Fn() -> OwnAddresses + Send + Sync>>,
    /// Peer and prefix. Each is judged as it is when it is reached, so one
    /// that has changed or gone since costs a lookup and does no harm.
    owed_v4: BTreeSet<(IpAddr, Nlri<Ipv4Addr>)>,
    owed_v6: BTreeSet<(IpAddr, Nlri<Ipv6Addr>)>,
}

impl OwnAddressWatch {
    pub(super) fn current(&self) -> &Arc<OwnAddresses> {
        &self.current
    }

    pub(super) fn owes_import(&self) -> bool {
        !self.owed_v4.is_empty() || !self.owed_v6.is_empty()
    }
}

/// The address `IngressGate` judges a next hop by.
fn judged_by(next_hop: Option<&NextHop>) -> Option<IpAddr> {
    Some(match *next_hop? {
        NextHop::V4(a) => a.into(),
        NextHop::V6(a) | NextHop::V6WithLinkLocal { global: a, .. } => a.into(),
    })
}

/// `peer`'s routes whose next hop is one of `ours` in one set and not in the
/// other.
fn affected<A: ironbgp_types::IpAddress>(
    peer: IpAddr,
    adj_rib_in: &AdjRibIn<A>,
    before: &OwnAddresses,
    after: &OwnAddresses,
) -> Vec<(IpAddr, Nlri<A>)> {
    adj_rib_in
        .routes()
        .filter(|(_, route)| {
            judged_by(route.next_hop.as_ref())
                .is_some_and(|a| before.contains(a) != after.contains(a))
        })
        .map(|(nlri, _)| (peer, *nlri))
        .collect()
}

impl DaemonState {
    /// Sets where the host's addresses are read from. They are read at each
    /// [`on_fib_change`](Self::on_fib_change), the first being the end of the
    /// first dump of the kernel's tables.
    // Called only in Linux production code; tests call it on all platforms.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn read_own_addresses_with(
        &mut self,
        read: impl Fn() -> OwnAddresses + Send + Sync + 'static,
    ) {
        self.own_addresses.read = Some(Box::new(read));
    }

    /// Reads the host's addresses and, if they changed, queues the received
    /// routes whose next hop became, or is no longer, one of them.
    ///
    /// Finding them reads every received route once, in this hold; importing
    /// them is done in bounded steps by
    /// [`step_fib_recompute`](Self::step_fib_recompute).
    pub(super) fn follow_own_addresses(&mut self) {
        let Some(read) = &self.own_addresses.read else {
            return;
        };
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::OwnAddressChangeIgnored) {
            return;
        }
        let after = read();
        if after == *self.own_addresses.current {
            return;
        }
        let before = std::mem::replace(&mut self.own_addresses.current, Arc::new(after));
        let after = Arc::clone(&self.own_addresses.current);
        let mut routes = 0;
        for (peer, adj_rib_in) in &self.adj_ribs_in {
            let found = affected(*peer, adj_rib_in, &before, &after);
            routes += found.len();
            self.own_addresses.owed_v4.extend(found);
        }
        for (peer, adj_rib_in) in &self.adj_ribs_in_v6 {
            let found = affected(*peer, adj_rib_in, &before, &after);
            routes += found.len();
            self.own_addresses.owed_v6.extend(found);
        }
        if routes > 0 {
            tracing::warn!(
                routes,
                "this host's addresses changed: received routes whose NEXT_HOP became, or is \
                 no longer, one of them are judged again (RFC 4271 §6.3 (a))"
            );
        }
    }

    /// Imports again at most [`FIB_RECOMPUTE_PREFIXES`] of the routes queued,
    /// or for [`FIB_RECOMPUTE_TIME`] from `started`, and sends what changed.
    pub(super) fn step_own_address_import(&mut self, started: Instant) {
        #[cfg(test)]
        let unbounded = super::mutants::active(super::mutants::Mutant::OwnAddressImportInOneHold);
        #[cfg(not(test))]
        let unbounded = false;
        let mut run = 0_usize;
        let mut more = || {
            let go = unbounded
                || (run < FIB_RECOMPUTE_PREFIXES
                    && !(run > 0
                        && run.is_multiple_of(64)
                        && started.elapsed() >= FIB_RECOMPUTE_TIME));
            // Once spent, spent for the other family too.
            run += usize::from(go);
            go
        };

        let (mut effects, mut nlris) = (RibEffects::default(), Vec::new());
        while !self.own_addresses.owed_v4.is_empty() && more() {
            if let Some((peer, nlri)) = self.own_addresses.owed_v4.pop_first()
                && let Some(effect) = self.import_again_v4(peer, &nlri)
            {
                effects.push(effect);
                nlris.push(nlri);
            }
        }
        let (mut effects_v6, mut nlris_v6) = (RibEffects::default(), Vec::new());
        while !self.own_addresses.owed_v6.is_empty() && more() {
            if let Some((peer, nlri)) = self.own_addresses.owed_v6.pop_first()
                && let Some(effect) = self.import_again_v6(peer, &nlri)
            {
                effects_v6.push(effect);
                nlris_v6.push(nlri);
            }
        }

        if !nlris.is_empty() {
            self.program_fib_v4(effects);
            self.propagate_to_all_peers(&nlris);
            self.emit_route_events(&nlris);
        }
        if !nlris_v6.is_empty() {
            self.program_fib_v6(effects_v6);
            self.propagate_to_all_peers_v6(&nlris_v6);
        }
    }

    /// Judges `peer`'s route for `nlri` as its arrival now would. `None` if
    /// there is none, or its prefix's selection is still deferred (RFC 4724
    /// §4.1, ADR-089), which then judges it itself.
    fn import_again_v4(
        &mut self,
        peer: IpAddr,
        nlri: &Nlri<Ipv4Addr>,
    ) -> Option<ImportEffect<Ipv4Addr>> {
        let deferral = &self.selection_deferral;
        if deferral.v4_phase() == Phase::Deferred || deferral.v4_pending(nlri) {
            return None;
        }
        let raw = self.adj_ribs_in.get(&peer)?.get_shared(nlri)?;
        let no_agreement = PeerBlackhole::denied();
        let blackhole = self.blackhole_sessions.get(&peer).unwrap_or(&no_agreement);
        let pipeline = ImportPipeline {
            policy: self.import_policies.get(&peer)?,
            blackhole: &blackhole.v4,
        };
        let mut decision = pipeline.classify_gated(&self.ingress_gate(peer), raw);
        decision.share_if_unchanged(raw);
        count(peer, &decision);
        let oracle = Arc::clone(&self.oracle_v4);
        Some(decision.apply(
            PeerId::from(peer),
            nlri,
            &mut Arc::make_mut(&mut self.rib).loc_rib,
            &mut self.blackholes.v4,
            &*oracle,
        ))
    }

    /// IPv6 counterpart of [`import_again_v4`](Self::import_again_v4).
    fn import_again_v6(
        &mut self,
        peer: IpAddr,
        nlri: &Nlri<Ipv6Addr>,
    ) -> Option<ImportEffect<Ipv6Addr>> {
        let deferral = &self.selection_deferral;
        if deferral.v6_phase() == Phase::Deferred || deferral.v6_pending(nlri) {
            return None;
        }
        let raw = self.adj_ribs_in_v6.get(&peer)?.get_shared(nlri)?;
        let no_agreement = PeerBlackhole::denied();
        let blackhole = self.blackhole_sessions.get(&peer).unwrap_or(&no_agreement);
        let pipeline = ImportPipeline {
            policy: self.import_policies_v6.get(&peer)?,
            blackhole: &blackhole.v6,
        };
        let mut decision = pipeline.classify_gated(&self.ingress_gate(peer), raw);
        decision.share_if_unchanged(raw);
        count(peer, &decision);
        let oracle = Arc::clone(&self.oracle_v6);
        Some(decision.apply(
            PeerId::from(peer),
            nlri,
            &mut Arc::make_mut(&mut self.rib).loc_rib_v6,
            &mut self.blackholes.v6,
            &*oracle,
        ))
    }
}

/// Counts a rejection as soft reconfiguration does.
fn count<A: ironbgp_types::IpAddress>(peer: IpAddr, decision: &ImportDecision<A>) {
    let mut tally = ImportTally::default();
    tally.record(decision);
    crate::metrics::on_import_reject(peer, tally.rejected);
}
