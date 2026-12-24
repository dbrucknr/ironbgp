// daemon/fib.rs — RIB/FIB operations: insert, withdraw, recompute, snapshot, FIB change handling.
use super::displaced::AskedFor;
#[allow(clippy::wildcard_imports)]
use super::*;
use ironbgp_types::IpAddress;
use std::collections::BTreeSet;

/// The most owed prefixes one [`DaemonState::step_fib_recompute`] re-runs.
pub(crate) const FIB_RECOMPUTE_PREFIXES: usize = 4096;

/// How long one [`DaemonState::step_fib_recompute`] re-runs prefixes before it
/// stops, checked every 64. Sending what changed comes on top. The outbound
/// walk's step uses the same bound (ADR-022).
pub(crate) const FIB_RECOMPUTE_TIME: std::time::Duration = std::time::Duration::from_millis(2);

/// Which port calls a batch of [`RibEffects`] translates to.
///
/// The kernel route for a prefix is either the Loc-RIB's forwarding route or an
/// RFC 7999 null route, never both:
///
/// - a best-path change for a prefix that currently holds an authorized
///   blackhole is **not** programmed — the null route owns the kernel entry
///   (it is the more specific, locally authorized intent) and the Loc-RIB's
///   candidate stays in the Loc-RIB, ready for when the blackhole goes;
/// - when the last blackhole for a prefix is withdrawn, the null route is
///   removed and, if the Loc-RIB has a best route for it, that route is
///   programmed again (a blackhole bypasses the Loc-RIB, so no best-path
///   change announces it).
///
/// A best route that is not [`installable`] is not programmed. When one becomes
/// best, the kernel route this daemon added for the prefix, if any, is removed.
/// That is this project's policy (ADR-109), which RFC 4271 §3.2 leaves to it:
/// the kernel holds the selected route where it is installable, and otherwise
/// none of ours. Another source's route for the prefix is never touched.
///
/// Returns the learned routes that originated ones displaced, each with its
/// peer (see [`AskedFor`]). Apart from that record it only calls the closures
/// it is given.
fn program_effects<A: IpAddress>(
    effects: RibEffects<A>,
    book: &BlackholeBook<A>,
    selection: Selection<'_, A>,
    apply: impl Fn(BestPathChange<A>),
    install_blackhole: impl Fn(Nlri<A>),
    withdraw_blackhole: impl Fn(Nlri<A>),
) -> Vec<(Nlri<A>, PeerId)> {
    let Selection {
        loc_rib,
        originated,
        asked,
        oracle,
    } = selection;
    let mut displaced = Vec::new();
    for change in effects.best {
        let nlri = match &change {
            BestPathChange::Announced(n, _) | BestPathChange::Withdrawn(n) => *n,
            BestPathChange::Unchanged => continue,
        };
        if !book.is_blackholed(&nlri) {
            apply(match change {
                BestPathChange::Announced(n, route) if !installable(route.view()) => {
                    if let Some(peer) = asked.originated(&n, loc_rib, oracle) {
                        displaced.push((n, peer));
                    }
                    BestPathChange::Withdrawn(n)
                }
                BestPathChange::Announced(n, route) => {
                    if originated.contains(&n) {
                        asked.learned(n, loc_rib);
                    }
                    BestPathChange::Announced(n, route)
                }
                change => {
                    asked.clear(&nlri);
                    change
                }
            });
        }
    }
    for change in effects.blackhole {
        match change {
            BlackholeChange::Install(n) => {
                asked.clear(&n);
                install_blackhole(n);
            }
            BlackholeChange::Withdraw(n) => {
                withdraw_blackhole(n);
                if !book.is_blackholed(&n)
                    && let Some(route) = loc_rib.best(&n)
                    && installable(route)
                {
                    if originated.contains(&n) {
                        asked.learned(n, loc_rib);
                    }
                    apply(BestPathChange::Announced(n, route.to_route()));
                }
            }
        }
    }
    displaced
}

/// One family's selection, as [`program_effects`] reads it.
struct Selection<'a, A: IpAddress> {
    loc_rib: &'a LocRib<A>,
    originated: &'a BTreeSet<Nlri<A>>,
    asked: &'a mut AskedFor<A>,
    oracle: &'a dyn NextHopOracle,
}

/// Whether a best route belongs in the kernel: one a peer sent does, one
/// originated here does not, in either family (ADR-109).
///
/// An originated route says what to advertise. Its next hop is meant for the
/// peers, and is not an instruction to this host's forwarding table. RFC 4271
/// §3.2 leaves it to local policy "whether a specific BGP route should be
/// installed in the Routing Table".
fn installable<A: IpAddress>(route: RouteRef<'_, A>) -> bool {
    route.peer_type() != PeerType::Local
}

/// The prefixes whose best path a batch of Loc-RIB mutations removed or
/// replaced.
pub(super) fn changed_nlris<A: IpAddress>(changes: &[BestPathChange<A>]) -> Vec<Nlri<A>> {
    changes
        .iter()
        .filter_map(|c| match c {
            BestPathChange::Announced(n, _) | BestPathChange::Withdrawn(n) => Some(*n),
            BestPathChange::Unchanged => None,
        })
        .collect()
}

impl DaemonState {
    /// Programs one IPv4 batch of RIB effects into the FIB port, if there is one.
    ///
    /// A locally originated route is never installed: when one becomes best,
    /// the kernel route this daemon added for the prefix is removed (see
    /// [`installable`]), and a learned route displaced so is reported.
    ///
    /// While IPv4 selection is deferred (RFC 4724 §4.1, ADR-089), the
    /// changes are held back: see
    /// [`SelectionDeferral::hold_fib_v4`](super::deferral::SelectionDeferral::hold_fib_v4).
    pub(super) fn program_fib_v4(&mut self, effects: RibEffects<Ipv4Addr>) {
        if self.fib_manager.is_none() {
            return;
        }
        let effects = self.selection_deferral.hold_fib_v4(effects);
        self.bound_pending_selection();
        if let Some(fm) = &self.fib_manager {
            let displaced = program_effects(
                effects,
                &self.blackholes.v4,
                Selection {
                    loc_rib: &self.rib.loc_rib,
                    originated: &self.rib.originated_routes,
                    asked: &mut self.displacements.v4,
                    oracle: &*self.oracle_v4,
                },
                |c| fm.apply_v4(c),
                |n| fm.apply_blackhole_v4(n),
                |n| fm.withdraw_blackhole_v4(n),
            );
            self.displacements
                .report(AfiSafi::IPV4_UNICAST, &displaced, Instant::now());
        }
    }

    /// Before `nlri` is originated: notes the learned route the kernel was
    /// last asked for, which the originated one may displace. None was while a
    /// null route has the prefix. While selection is deferred no learned
    /// route is in the Loc-RIB (ADR-089), so there is none to note.
    pub(super) fn note_asked_v4(&mut self, nlri: Nlri<Ipv4Addr>) {
        if self.fib_manager.is_some()
            && !self.blackholes.v4.is_blackholed(&nlri)
            && self.rib.loc_rib.best(&nlri).is_some_and(installable)
        {
            self.displacements.v4.learned(nlri, &self.rib.loc_rib);
        }
    }

    /// IPv6 counterpart of [`note_asked_v4`](Self::note_asked_v4).
    pub(super) fn note_asked_v6(&mut self, nlri: Nlri<Ipv6Addr>) {
        if self.fib_manager.is_some()
            && !self.blackholes.v6.is_blackholed(&nlri)
            && self.rib.loc_rib_v6.best(&nlri).is_some_and(installable)
        {
            self.displacements.v6.learned(nlri, &self.rib.loc_rib_v6);
        }
    }

    /// IPv6 counterpart of [`program_fib_v4`](Self::program_fib_v4).
    ///
    /// Held back while IPv6 selection is deferred, as for IPv4.
    pub(super) fn program_fib_v6(&mut self, effects: RibEffects<Ipv6Addr>) {
        if self.fib_manager.is_none() {
            return;
        }
        let effects = self.selection_deferral.hold_fib_v6(effects);
        self.bound_pending_selection();
        if let Some(fm) = &self.fib_manager {
            let displaced = program_effects(
                effects,
                &self.blackholes.v6,
                Selection {
                    loc_rib: &self.rib.loc_rib_v6,
                    originated: &self.rib.originated_routes_v6,
                    asked: &mut self.displacements.v6,
                    oracle: &*self.oracle_v6,
                },
                |c| fm.apply_v6(c),
                |n| fm.apply_blackhole_v6(n),
                |n| fm.withdraw_blackhole_v6(n),
            );
            self.displacements
                .report(AfiSafi::IPV6_UNICAST, &displaced, Instant::now());
        }
    }

    pub(crate) fn rib_insert_v4(
        &mut self,
        peer: PeerId,
        route: Route<Ipv4Addr>,
    ) -> BestPathChange<Ipv4Addr> {
        let oracle = Arc::clone(&self.oracle_v4);
        self.rib_mut().loc_rib.insert(peer, route, &*oracle)
    }

    pub(crate) fn rib_withdraw_v4(
        &mut self,
        peer: &PeerId,
        nlri: &Nlri<Ipv4Addr>,
    ) -> BestPathChange<Ipv4Addr> {
        let oracle = Arc::clone(&self.oracle_v4);
        self.rib_mut().loc_rib.withdraw(peer, nlri, &*oracle)
    }

    pub(crate) fn rib_withdraw_peer_v4(&mut self, peer: &PeerId) -> Vec<BestPathChange<Ipv4Addr>> {
        self.rib_withdraw_peer_from_v4(peer, Vec::new())
    }

    /// [`rib_withdraw_peer_v4`](Self::rib_withdraw_peer_v4), looking first at
    /// `likely` (`LocRib::withdraw_peer_from`). Leaves the snapshot alone for
    /// a peer with no candidates.
    pub(crate) fn rib_withdraw_peer_from_v4(
        &mut self,
        peer: &PeerId,
        likely: Vec<Nlri<Ipv4Addr>>,
    ) -> Vec<BestPathChange<Ipv4Addr>> {
        if self.rib.loc_rib.candidate_count(peer) == 0 {
            return Vec::new();
        }
        let oracle = Arc::clone(&self.oracle_v4);
        self.rib_mut()
            .loc_rib
            .withdraw_peer_from(peer, likely, &*oracle)
    }

    pub(crate) fn rib_insert_v6(
        &mut self,
        peer: PeerId,
        route: Route<Ipv6Addr>,
    ) -> BestPathChange<Ipv6Addr> {
        let oracle = Arc::clone(&self.oracle_v6);
        self.rib_mut().loc_rib_v6.insert(peer, route, &*oracle)
    }

    pub(crate) fn rib_withdraw_v6(
        &mut self,
        peer: &PeerId,
        nlri: &Nlri<Ipv6Addr>,
    ) -> BestPathChange<Ipv6Addr> {
        let oracle = Arc::clone(&self.oracle_v6);
        self.rib_mut().loc_rib_v6.withdraw(peer, nlri, &*oracle)
    }

    pub(crate) fn rib_withdraw_peer_v6(&mut self, peer: &PeerId) -> Vec<BestPathChange<Ipv6Addr>> {
        self.rib_withdraw_peer_from_v6(peer, Vec::new())
    }

    /// [`rib_withdraw_peer_from_v4`](Self::rib_withdraw_peer_from_v4) for
    /// IPv6.
    pub(crate) fn rib_withdraw_peer_from_v6(
        &mut self,
        peer: &PeerId,
        likely: Vec<Nlri<Ipv6Addr>>,
    ) -> Vec<BestPathChange<Ipv6Addr>> {
        if self.rib.loc_rib_v6.candidate_count(peer) == 0 {
            return Vec::new();
        }
        let oracle = Arc::clone(&self.oracle_v6);
        self.rib_mut()
            .loc_rib_v6
            .withdraw_peer_from(peer, likely, &*oracle)
    }

    /// Re-evaluates best-path for every IPv4 prefix in the Loc-RIB using the
    /// current oracle.  Returns only the prefixes whose best path changed.
    ///
    /// Called when the kernel FIB changes (next-hop gained / lost) so that
    /// routes whose next-hop became unreachable are withdrawn and routes that
    /// recovered are re-announced.
    pub(crate) fn rib_recompute_all_v4(&mut self) -> Vec<BestPathChange<Ipv4Addr>> {
        let oracle = Arc::clone(&self.oracle_v4);
        self.rib_mut().loc_rib.recompute_all(&*oracle)
    }

    /// Re-evaluates best-path for every IPv6 prefix in the Loc-RIB.
    pub(crate) fn rib_recompute_all_v6(&mut self) -> Vec<BestPathChange<Ipv6Addr>> {
        let oracle = Arc::clone(&self.oracle_v6);
        self.rib_mut().loc_rib_v6.recompute_all(&*oracle)
    }

    /// Returns a cheap clone of the snapshot Arc for lock-free gRPC reads.
    ///
    /// gRPC handlers call this while holding the outer `RwLock` read guard,
    /// then immediately release the lock. All subsequent work runs against
    /// the cloned Arc without holding any lock.
    pub(crate) fn snapshot(&self) -> Arc<RibSnapshot> {
        Arc::clone(&self.rib)
    }

    /// Returns a mutable reference to the snapshot.
    ///
    /// Uses copy-on-write semantics: free when no readers hold a clone (the
    /// common case during BGP convergence); allocates a fresh `RibSnapshot`
    /// only when a concurrent gRPC read is in flight.
    pub(crate) fn rib_mut(&mut self) -> &mut RibSnapshot {
        Arc::make_mut(&mut self.rib)
    }

    /// The kernel routing table next hops resolve against changed (#421).
    ///
    /// Queues a re-run of selection for the prefixes whose next hops now
    /// resolve differently, and only those ([`LocRib::reresolve`]; RFC 4271
    /// §9.1.2: "If either the immediate next-hop or the IGP cost to the
    /// NEXT_HOP [...] changes, Phase 2 Route Selection MUST be performed
    /// again"), then runs the first [`step_fib_recompute`](Self::step_fib_recompute).
    /// The event loop runs the rest, one bounded step per hold, while
    /// [`fib_recompute_owed`](Self::fib_recompute_owed).
    ///
    /// [`LocRib::reresolve`]: ironbgp_rib::LocRib::reresolve
    pub(crate) fn on_fib_change(&mut self) {
        // First: a received route whose next hop is now this host is not a
        // candidate for what follows.
        self.follow_own_addresses();
        #[cfg(test)]
        let (all, nothing) = (
            super::mutants::active(super::mutants::Mutant::FibChangeRecomputesAll),
            super::mutants::active(super::mutants::Mutant::FibChangeRecomputesNothing),
        );
        #[cfg(not(test))]
        let (all, nothing) = (false, false);
        if all {
            let v4 = self.rib_recompute_all_v4();
            let v6 = self.rib_recompute_all_v6();
            self.apply_recomputed(v4, v6);
        } else if !nothing {
            let oracle_v4 = Arc::clone(&self.oracle_v4);
            let oracle_v6 = Arc::clone(&self.oracle_v6);
            let rib = self.rib_mut();
            rib.loc_rib.reresolve(&*oracle_v4);
            rib.loc_rib_v6.reresolve(&*oracle_v6);
        }
        // A route whose best path stands may still forward elsewhere now
        // (RFC 4271 §9.1.2: a changed immediate next hop).
        if let Some(fm) = &self.fib_manager {
            fm.on_routing_change();
        }
        self.step_fib_recompute();
    }

    /// Whether re-runs queued by [`on_fib_change`](Self::on_fib_change) are
    /// still owed, of selection or of import.
    pub(crate) fn fib_recompute_owed(&self) -> bool {
        self.own_addresses.owes_import()
            || self.rib.loc_rib.owes_recompute()
            || self.rib.loc_rib_v6.owes_recompute()
    }

    /// Re-runs selection for at most [`FIB_RECOMPUTE_PREFIXES`] owed prefixes,
    /// or for [`FIB_RECOMPUTE_TIME`], and sends what changed: one hold's work.
    ///
    /// Each prefix is run against the oracle and candidates as they are when
    /// it is reached, and its change is propagated in the same hold, so a
    /// block or withdrawal made between steps is never undone by a later
    /// step. Prefixes not yet reached keep their selection until then; a new
    /// kernel change restarts the walk of every next hop it touches.
    pub(crate) fn step_fib_recompute(&mut self) {
        if !self.fib_recompute_owed() {
            return;
        }
        let started = Instant::now();
        // The walk after a change of the host's addresses, and selection, in
        // holds of their own. By turns: the walk is as long as the tables, and
        // selection does not wait for its end.
        let selection = self.rib.loc_rib.owes_recompute() || self.rib.loc_rib_v6.owes_recompute();
        let walk = self.own_addresses.owes_import();
        if walk && (self.own_addresses.take_turn() || !selection) {
            self.step_own_address_import(started);
            return;
        }
        #[cfg(test)]
        let unbounded = super::mutants::active(super::mutants::Mutant::FibRecomputeInOneHold);
        #[cfg(not(test))]
        let unbounded = false;
        let mut run = 0_usize;
        let mut more = || {
            if !unbounded
                && (run >= FIB_RECOMPUTE_PREFIXES
                    || (run > 0
                        && run.is_multiple_of(64)
                        && started.elapsed() >= FIB_RECOMPUTE_TIME))
            {
                return false;
            }
            run += 1;
            true
        };
        let oracle_v4 = Arc::clone(&self.oracle_v4);
        let oracle_v6 = Arc::clone(&self.oracle_v6);
        let rib = self.rib_mut();
        let v4 = rib.loc_rib.recompute_owed(&*oracle_v4, &mut more);
        let v6 = rib.loc_rib_v6.recompute_owed(&*oracle_v6, &mut more);
        self.apply_recomputed(v4, v6);
    }

    /// Programs and propagates the changes a recompute made.
    fn apply_recomputed(
        &mut self,
        fib_changes_v4: Vec<BestPathChange<Ipv4Addr>>,
        fib_changes_v6: Vec<BestPathChange<Ipv6Addr>>,
    ) {
        let changed_nlris_v4 = changed_nlris(&fib_changes_v4);
        let changed_nlris_v6 = changed_nlris(&fib_changes_v6);

        if !changed_nlris_v4.is_empty() || !changed_nlris_v6.is_empty() {
            tracing::debug!(
                changed_v4 = changed_nlris_v4.len(),
                changed_v6 = changed_nlris_v6.len(),
                "FIB change triggered best-path re-evaluation"
            );
        }

        // Through the blackhole-aware path: a next hop that becomes resolvable
        // must not replace a null route the book still holds for the prefix.
        self.program_fib_v4(RibEffects::from_best(fib_changes_v4));
        self.program_fib_v6(RibEffects::from_best(fib_changes_v6));

        if !changed_nlris_v4.is_empty() {
            self.propagate_to_all_peers(&changed_nlris_v4);
            self.emit_route_events(&changed_nlris_v4);
        }
        if !changed_nlris_v6.is_empty() {
            self.propagate_to_all_peers_v6(&changed_nlris_v6);
            self.emit_route_events_v6(&changed_nlris_v6);
        }
    }
}
