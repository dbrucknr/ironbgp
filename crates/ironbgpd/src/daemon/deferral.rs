// daemon/deferral.rs — RFC 4724 §4.1 Restarting-Speaker Selection_Deferral_Timer.
#[allow(clippy::wildcard_imports)]
use super::*;
use std::collections::BTreeSet;
use std::time::Duration;

/// The most pending prefixes one [`DaemonState::step_selection`] selects.
/// Each costs one import per peer that holds a route for it, and one FIB
/// change.
pub(crate) const SELECTION_STEP_PREFIXES: usize = 4096;

/// How long one [`DaemonState::step_selection`] selects before it stops,
/// checked every 64 prefixes: the hold of the state lock that ADR-022 sets
/// for whole-table work.
pub(crate) const SELECTION_STEP_TIME: Duration = Duration::from_millis(2);

/// How many pending prefixes beyond twice the routes held may accumulate
/// before [`DaemonState::bound_pending_selection`] sweeps out those with
/// nothing left to select.
pub(crate) const PENDING_SLACK: usize = 4096;

/// The RFC 4724 §4.1 Restarting-Speaker deferral of route selection,
/// independently per address family (ADR-089, which supersedes the
/// export-only design this type had before #546).
///
/// RFC 4724 §4.1: the Restarting Speaker "MUST defer route selection for an
/// address family until it either (a) receives the End-of-RIB marker from
/// all its peers (excluding the ones with the "Restart State" bit set in the
/// received capability and excluding the ones that do not advertise the
/// graceful restart capability) or (b) the Selection_Deferral_Timer referred
/// to below has expired. It is noted that prior to route selection, the
/// speaker has no routes to advertise to its peers and no routes to update
/// the forwarding state."
///
/// Each family moves through three [`Phase`]s, one way:
///
/// - [`Phase::Deferred`]: what peers send goes into their Adj-RIBs-In only.
///   No peer route reaches the Loc-RIB, the FIB or another peer; the
///   prefixes touched are recorded as *pending* selection. Locally originated
///   routes enter the Loc-RIB at once, but are not programmed or advertised
///   either: their prefixes are pending too when there is a FIB to program.
/// - [`Phase::Selecting`]: the gate has released (path (a) or (b)). The
///   daemon selects the pending prefixes in prefix order, a bounded step per
///   hold of the state lock ([`DaemonState::step_selection`]), and programs
///   each prefix's result as it is selected. A prefix not pending is handled
///   as usual. Advertisement still waits.
/// - [`Phase::Released`]: nothing is pending. Every established peer is sent
///   the family's table and its End-of-RIB, and the family is handled as
///   usual from then on. It never defers again, even if a peer later
///   disconnects.
pub(crate) struct SelectionDeferral {
    /// `None` when there is no timer to wait for: the feature is disabled,
    /// or the timer has yet to be started (see [`held`](Self::held)).
    deadline: Option<Instant>,
    /// How long the timer runs, for [`start_timer`](Self::start_timer).
    duration: Duration,
    v4: Phase,
    v6: Phase,
    /// The IPv4 prefixes whose selection is still owed: every prefix a peer
    /// announced or withdrew while the family was deferred, and every
    /// locally originated prefix whose forwarding was held back, as long as
    /// a route for it is still held. A prefix an UPDATE leaves with no route
    /// held is dropped at once; others (a peer gone, an originated route
    /// withdrawn) are swept once the set exceeds twice the routes held plus
    /// [`PENDING_SLACK`] ([`DaemonState::bound_pending_selection`]). So it is
    /// bounded by the Adj-RIBs-In (each bounded by its peer's
    /// `max_prefixes`) and the Loc-RIB. Empty once released.
    pending_v4: BTreeSet<Nlri<Ipv4Addr>>,
    /// IPv6 counterpart of `pending_v4`.
    pending_v6: BTreeSet<Nlri<Ipv6Addr>>,
    /// The most prefixes one [`DaemonState::step_selection`] selects:
    /// [`SELECTION_STEP_PREFIXES`], or less in tests, which show that the
    /// result does not depend on it.
    step_prefixes: usize,
}

/// Where one address family stands in the restarting speaker's deferral of
/// route selection. See [`SelectionDeferral`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Waiting for End-of-RIB or the timer: no selection of peers' routes,
    /// no forwarding change, no advertisement.
    Deferred,
    /// Released; the pending prefixes are being selected. No advertisement
    /// yet.
    Selecting,
    /// Selected and advertised as usual.
    Released,
}

impl SelectionDeferral {
    /// Constructs armed state with both families deferred, deadline at
    /// `daemon_start + deferral_secs`. `deferral_secs == 0` constructs
    /// pre-released state instead — the feature is a true no-op when
    /// disabled, identical to [`disabled`](Self::disabled).
    pub(crate) fn new(daemon_start: Instant, deferral_secs: u16) -> Self {
        if deferral_secs == 0 {
            return Self::disabled();
        }
        let mut deferral = Self::held(deferral_secs);
        deferral.start_timer(daemon_start);
        deferral
    }

    /// Both families deferred with the timer not yet running, for a daemon
    /// whose sessions are held back (`replay_timeout`): the wait it bounds,
    /// for peers' End-of-RIB, cannot begin before the sessions do.
    pub(crate) fn held(deferral_secs: u16) -> Self {
        if deferral_secs == 0 {
            return Self::disabled();
        }
        Self {
            deadline: None,
            duration: Duration::from_secs(u64::from(deferral_secs)),
            v4: Phase::Deferred,
            v6: Phase::Deferred,
            pending_v4: BTreeSet::new(),
            pending_v6: BTreeSet::new(),
            step_prefixes: SELECTION_STEP_PREFIXES,
        }
    }

    /// Starts the timer, if there is still something to defer and it is not
    /// running.
    pub(crate) fn start_timer(&mut self, now: Instant) {
        if self.v4 == Phase::Deferred || self.v6 == Phase::Deferred {
            self.deadline.get_or_insert(now + self.duration);
        }
    }

    /// Pre-released state used by `DaemonState::new()`, before `run_with`
    /// has a real `daemon_start`/config to build the armed version from.
    pub(crate) fn disabled() -> Self {
        Self {
            deadline: None,
            duration: Duration::ZERO,
            v4: Phase::Released,
            v6: Phase::Released,
            pending_v4: BTreeSet::new(),
            pending_v6: BTreeSet::new(),
            step_prefixes: SELECTION_STEP_PREFIXES,
        }
    }

    /// Deadline to sleep until, or `None` when there is nothing left to wait
    /// for (no family still deferred, or the feature is disabled).
    pub(crate) fn pending_deadline(&self) -> Option<Instant> {
        if self.v4 == Phase::Deferred || self.v6 == Phase::Deferred {
            self.deadline
        } else {
            None
        }
    }

    /// Wait-set-conditional release check (RFC 4724 §4.1 path (a)).
    ///
    /// `configured_peers` MUST be the full *configured* peer set (e.g.
    /// `RibSnapshot::peer_remote_as`'s keys), not just currently-established
    /// peers — at daemon startup zero peers are established yet, so an
    /// established-peers-only wait-set would let one fast peer's EOR release
    /// the gate before a slower peer has even connected, defeating the
    /// feature in the ordinary multi-peer-restart case. An unestablished
    /// configured peer therefore blocks release conservatively (bounded by
    /// the deadline, see [`force_release`](Self::force_release)).
    ///
    /// A peer blocks a family's release only while all of the following
    /// hold: it is established, it advertised the GracefulRestart
    /// capability at all — including with `restart_time == 0` (EOR-only
    /// mode; RFC 4724 §3 explicitly recommends this specifically so peers
    /// can be relied on for EOR timing, and §4.1's exclusion is for peers
    /// that "do not advertise the graceful restart capability", not for
    /// this case) — it is not itself restarting (`gr_peer_restarting`,
    /// its Restart State bit), and it has not yet sent that family's
    /// End-of-RIB marker. An established peer that never advertised GR at
    /// all, or that set its own Restart State bit, never blocks — excluded
    /// per the RFC text. Each family's gate additionally excludes established
    /// peers that did not negotiate that family (`ipv4_capable_peers`,
    /// `ipv6_capable_peers`): RFC 4724 §4.1 defers selection "for an address
    /// family", and a peer that does not exchange the family (RFC 4760 §8)
    /// has no End-of-RIB to send for it (#426).
    ///
    /// Idempotent and one-way: a family no longer deferred is left untouched
    /// and always contributes `false` to the returned tuple, regardless of
    /// what the current inputs would otherwise imply.
    ///
    /// Returns `(v4 newly released this call, v6 newly released this call)`:
    /// a released family is [`Phase::Selecting`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn recompute(
        &mut self,
        configured_peers: impl Iterator<Item = IpAddr>,
        peer_types: &HashMap<IpAddr, PeerType, impl std::hash::BuildHasher>,
        gr_advertised_peers: &HashSet<IpAddr, impl std::hash::BuildHasher>,
        gr_peer_restarting: &HashSet<IpAddr, impl std::hash::BuildHasher>,
        ipv4_capable_peers: &HashSet<IpAddr, impl std::hash::BuildHasher>,
        ipv6_capable_peers: &HashSet<IpAddr, impl std::hash::BuildHasher>,
        eor_received: &HashSet<IpAddr, impl std::hash::BuildHasher>,
        eor_received_v6: &HashSet<IpAddr, impl std::hash::BuildHasher>,
    ) -> (bool, bool) {
        if self.v4 != Phase::Deferred && self.v6 != Phase::Deferred {
            return (false, false);
        }

        // Already released ⇒ never "newly" blocks.
        let mut v4_blocked = self.v4 != Phase::Deferred;
        let mut v6_blocked = self.v6 != Phase::Deferred;

        for peer_ip in configured_peers {
            if !v4_blocked
                && family_blocks(
                    peer_ip,
                    false,
                    peer_types,
                    gr_advertised_peers,
                    gr_peer_restarting,
                    ipv4_capable_peers,
                    ipv6_capable_peers,
                    eor_received,
                    eor_received_v6,
                )
            {
                v4_blocked = true;
            }
            if !v6_blocked
                && family_blocks(
                    peer_ip,
                    true,
                    peer_types,
                    gr_advertised_peers,
                    gr_peer_restarting,
                    ipv4_capable_peers,
                    ipv6_capable_peers,
                    eor_received,
                    eor_received_v6,
                )
            {
                v6_blocked = true;
            }
            if v4_blocked && v6_blocked {
                break;
            }
        }

        let v4_transitioned = self.v4 == Phase::Deferred && !v4_blocked;
        let v6_transitioned = self.v6 == Phase::Deferred && !v6_blocked;
        if v4_transitioned {
            self.v4 = Phase::Selecting;
        }
        if v6_transitioned {
            self.v6 = Phase::Selecting;
        }
        (v4_transitioned, v6_transitioned)
    }

    /// Unconditional release — RFC 4724 §4.1 path (b), the
    /// Selection_Deferral_Timer expiry. Overrides an unsatisfied wait-set.
    ///
    /// Returns which families newly transitioned to [`Phase::Selecting`]
    /// (families no longer deferred contribute `false`).
    pub(crate) fn force_release(&mut self) -> (bool, bool) {
        let v4_transitioned = self.v4 == Phase::Deferred;
        let v6_transitioned = self.v6 == Phase::Deferred;
        if v4_transitioned {
            self.v4 = Phase::Selecting;
        }
        if v6_transitioned {
            self.v6 = Phase::Selecting;
        }
        (v4_transitioned, v6_transitioned)
    }

    /// Whether IPv4 advertisement is still held: the family is deferred, or
    /// its pending prefixes are still being selected.
    pub(crate) fn v4_deferred(&self) -> bool {
        self.v4 != Phase::Released
    }

    /// IPv6 counterpart of [`v4_deferred`](Self::v4_deferred).
    pub(crate) fn v6_deferred(&self) -> bool {
        self.v6 != Phase::Released
    }

    /// Where IPv4 unicast stands.
    pub(crate) fn v4_phase(&self) -> Phase {
        self.v4
    }

    /// Where IPv6 unicast stands.
    pub(crate) fn v6_phase(&self) -> Phase {
        self.v6
    }

    /// Whether IPv4 selection of `nlri` is still owed.
    pub(crate) fn v4_pending(&self, nlri: &Nlri<Ipv4Addr>) -> bool {
        self.pending_v4.contains(nlri)
    }

    /// Whether IPv6 selection of `nlri` is still owed.
    pub(crate) fn v6_pending(&self, nlri: &Nlri<Ipv6Addr>) -> bool {
        self.pending_v6.contains(nlri)
    }

    /// How many prefixes of each family still await selection.
    pub(crate) fn pending_len(&self) -> (usize, usize) {
        (self.pending_v4.len(), self.pending_v6.len())
    }

    /// Records `nlris` as awaiting IPv4 selection. Only while the family is
    /// deferred: once it is selecting, nothing new becomes pending, so a
    /// prefix the walk has selected is never held back again.
    pub(crate) fn defer_v4(&mut self, nlris: impl IntoIterator<Item = Nlri<Ipv4Addr>>) {
        if self.v4 == Phase::Deferred {
            self.pending_v4.extend(nlris);
        }
    }

    /// IPv6 counterpart of [`defer_v4`](Self::defer_v4).
    pub(crate) fn defer_v6(&mut self, nlris: impl IntoIterator<Item = Nlri<Ipv6Addr>>) {
        if self.v6 == Phase::Deferred {
            self.pending_v6.extend(nlris);
        }
    }

    /// Takes `nlri` out of the IPv4 pending set, returning whether it was
    /// there. Only while selecting: a deferred family keeps its pending set
    /// whole until it is released.
    pub(crate) fn take_v4(&mut self, nlri: &Nlri<Ipv4Addr>) -> bool {
        self.v4 == Phase::Selecting && self.pending_v4.remove(nlri)
    }

    /// IPv6 counterpart of [`take_v4`](Self::take_v4).
    pub(crate) fn take_v6(&mut self, nlri: &Nlri<Ipv6Addr>) -> bool {
        self.v6 == Phase::Selecting && self.pending_v6.remove(nlri)
    }

    /// The next IPv4 prefix to select, in prefix order, taken out of the
    /// pending set. `None` unless selecting.
    pub(crate) fn next_v4(&mut self) -> Option<Nlri<Ipv4Addr>> {
        if self.v4 == Phase::Selecting {
            self.pending_v4.pop_first()
        } else {
            None
        }
    }

    /// IPv6 counterpart of [`next_v4`](Self::next_v4).
    pub(crate) fn next_v6(&mut self) -> Option<Nlri<Ipv6Addr>> {
        if self.v6 == Phase::Selecting {
            self.pending_v6.pop_first()
        } else {
            None
        }
    }

    /// Ends IPv4's selection if nothing is pending, returning whether it did:
    /// the family is then [`Phase::Released`].
    pub(crate) fn finish_v4(&mut self) -> bool {
        let done = self.v4 == Phase::Selecting && self.pending_v4.is_empty();
        if done {
            self.v4 = Phase::Released;
        }
        done
    }

    /// IPv6 counterpart of [`finish_v4`](Self::finish_v4).
    pub(crate) fn finish_v6(&mut self) -> bool {
        let done = self.v6 == Phase::Selecting && self.pending_v6.is_empty();
        if done {
            self.v6 = Phase::Released;
        }
        done
    }

    /// What of IPv4 `effects` may reach the FIB now (RFC 4724 §4.1: "prior
    /// to route selection, the speaker has no routes [...] to update the
    /// forwarding state"). While the family is deferred, nothing: the
    /// prefixes are recorded as pending, and selected and programmed once it
    /// is released. While it is selecting, everything but the prefixes still
    /// pending, which their selection programs. Once released, everything.
    pub(crate) fn hold_fib_v4(&mut self, effects: RibEffects<Ipv4Addr>) -> RibEffects<Ipv4Addr> {
        hold_fib(self.v4, &mut self.pending_v4, effects)
    }

    /// Drops the IPv4 prefixes for which `needed` is false from the pending
    /// set. Only while deferred.
    fn retain_v4(&mut self, needed: impl Fn(&Nlri<Ipv4Addr>) -> bool) {
        if self.v4 == Phase::Deferred {
            self.pending_v4.retain(|n| needed(n));
        }
    }

    /// IPv6 counterpart of [`retain_v4`](Self::retain_v4).
    fn retain_v6(&mut self, needed: impl Fn(&Nlri<Ipv6Addr>) -> bool) {
        if self.v6 == Phase::Deferred {
            self.pending_v6.retain(|n| needed(n));
        }
    }

    /// Takes `nlri` out of the IPv4 pending set while deferred.
    fn forget_v4(&mut self, nlri: &Nlri<Ipv4Addr>) {
        if self.v4 == Phase::Deferred {
            self.pending_v4.remove(nlri);
        }
    }

    /// IPv6 counterpart of [`forget_v4`](Self::forget_v4).
    fn forget_v6(&mut self, nlri: &Nlri<Ipv6Addr>) {
        if self.v6 == Phase::Deferred {
            self.pending_v6.remove(nlri);
        }
    }

    /// IPv6 counterpart of [`hold_fib_v4`](Self::hold_fib_v4).
    pub(crate) fn hold_fib_v6(&mut self, effects: RibEffects<Ipv6Addr>) -> RibEffects<Ipv6Addr> {
        hold_fib(self.v6, &mut self.pending_v6, effects)
    }

    /// The most prefixes one [`DaemonState::step_selection`] selects.
    pub(crate) fn step_prefixes(&self) -> usize {
        self.step_prefixes
    }

    /// Sets [`step_prefixes`](Self::step_prefixes), at least 1.
    #[cfg(test)]
    pub(crate) fn set_step_prefixes(&mut self, n: usize) {
        self.step_prefixes = n.max(1);
    }

    /// Whether either family is selecting: [`DaemonState::step_selection`]
    /// has work.
    pub(crate) fn selecting(&self) -> bool {
        self.v4 == Phase::Selecting || self.v6 == Phase::Selecting
    }
}

/// [`SelectionDeferral::hold_fib_v4`] for either family.
/// See [`DaemonState::selection_needed_v4`].
fn selection_needed<A: ironbgp_types::IpAddress + Ord>(
    loc_rib: &LocRib<A>,
    adj_ribs_in: &HashMap<IpAddr, AdjRibIn<A>, impl std::hash::BuildHasher>,
    nlri: &Nlri<A>,
) -> bool {
    loc_rib.best(nlri).is_some() || adj_ribs_in.values().any(|adj| adj.get(nlri).is_some())
}

fn hold_fib<A: ironbgp_types::IpAddress + Ord>(
    phase: Phase,
    pending: &mut BTreeSet<Nlri<A>>,
    mut effects: RibEffects<A>,
) -> RibEffects<A> {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::ForwardingNotHeld) {
        return effects;
    }
    let nlri_of = |change: &BestPathChange<A>| match change {
        BestPathChange::Announced(n, _) | BestPathChange::Withdrawn(n) => Some(*n),
        BestPathChange::Unchanged => None,
    };
    match phase {
        Phase::Released => effects,
        Phase::Deferred => {
            pending.extend(effects.best.iter().filter_map(nlri_of));
            pending.extend(effects.blackhole.iter().map(BlackholeChange::nlri));
            RibEffects::default()
        }
        Phase::Selecting => {
            effects
                .best
                .retain(|c| nlri_of(c).is_some_and(|n| !pending.contains(&n)));
            effects.blackhole.retain(|c| !pending.contains(&c.nlri()));
            effects
        }
    }
}

/// Whether `peer_ip` currently blocks release of one family (`is_v6`
/// selects v4 vs v6). See [`SelectionDeferral::recompute`]'s doc comment
/// for the membership rule this implements.
#[allow(clippy::too_many_arguments)]
fn family_blocks(
    peer_ip: IpAddr,
    is_v6: bool,
    peer_types: &HashMap<IpAddr, PeerType, impl std::hash::BuildHasher>,
    gr_advertised_peers: &HashSet<IpAddr, impl std::hash::BuildHasher>,
    gr_peer_restarting: &HashSet<IpAddr, impl std::hash::BuildHasher>,
    ipv4_capable_peers: &HashSet<IpAddr, impl std::hash::BuildHasher>,
    ipv6_capable_peers: &HashSet<IpAddr, impl std::hash::BuildHasher>,
    eor_received: &HashSet<IpAddr, impl std::hash::BuildHasher>,
    eor_received_v6: &HashSet<IpAddr, impl std::hash::BuildHasher>,
) -> bool {
    if !peer_types.contains_key(&peer_ip) {
        // Not yet established: unknown GR/EOR status — block conservatively,
        // bounded by the Selection_Deferral_Timer deadline.
        return true;
    }
    let negotiated = if is_v6 {
        ipv6_capable_peers.contains(&peer_ip)
    } else {
        ipv4_capable_peers.contains(&peer_ip)
    };
    if !negotiated {
        // Established but never negotiated this family (RFC 4760 §8) — not
        // part of its wait-set at all: it has no End-of-RIB to send for it.
        return false;
    }
    if !gr_advertised_peers.contains(&peer_ip) {
        // Established but never advertised GracefulRestart at all —
        // excluded per RFC 4724 §4.1. Note this is deliberately NOT
        // `gr_capable_peers` (restart_time > 0 only): a peer advertising
        // GR with restart_time == 0 (EOR-only mode) still counts as having
        // advertised the capability and must still be waited on.
        return false;
    }
    if gr_peer_restarting.contains(&peer_ip) {
        // Peer itself has the Restart State bit set — excluded per RFC 4724 §4.1.
        return false;
    }
    let eor = if is_v6 {
        eor_received_v6.contains(&peer_ip)
    } else {
        eor_received.contains(&peer_ip)
    };
    !eor
}

impl DaemonState {
    /// Recomputes the RFC 4724 §4.1 selection-deferral gate after any event
    /// that could satisfy it (EOR receipt, peer establishment, permanent
    /// peer removal). A family that releases starts selecting its pending
    /// prefixes ([`step_selection`](Self::step_selection)); once they are
    /// all selected, every established peer is sent the family's table and
    /// End-of-RIB.
    pub(super) fn recompute_selection_deferral(&mut self) {
        let configured: Vec<IpAddr> = self.rib.peer_remote_as.keys().copied().collect();
        let (v4_released, v6_released) = self.selection_deferral.recompute(
            configured.into_iter(),
            &self.rib.peer_types,
            &self.rib.gr_advertised_peers,
            &self.rib.gr_peer_restarting,
            &self.ipv4_capable_peers,
            &self.ipv6_capable_peers,
            &self.rib.eor_received,
            &self.rib.eor_received_v6,
        );
        self.begin_selection(v4_released, v6_released);
    }

    /// The Selection_Deferral_Timer expiry path (RFC 4724 §4.1 path (b)):
    /// unconditionally releases both families, as
    /// [`recompute_selection_deferral`](Self::recompute_selection_deferral)
    /// does for the families whose End-of-RIBs are in.
    ///
    /// Deliberately separate from calling `force_release()` followed by
    /// `recompute_selection_deferral()`: `force_release` already moves both
    /// families on, so a subsequent `recompute()` call would see nothing
    /// left to transition and skip the selection entirely. Driving it
    /// directly off `force_release`'s own return value avoids that trap.
    pub(super) fn force_release_selection_deferral(&mut self) {
        let (v4_released, v6_released) = self.selection_deferral.force_release();
        self.begin_selection(v4_released, v6_released);
    }

    /// Starts selecting each family that just released, with a first step
    /// in this hold. A family with nothing pending is released at once.
    fn begin_selection(&mut self, v4_released: bool, v6_released: bool) {
        if !v4_released && !v6_released {
            return;
        }
        let (pending_v4, pending_v6) = self.selection_deferral.pending_len();
        if v4_released {
            tracing::info!(
                pending = pending_v4,
                "RFC 4724 §4.1: IPv4 selection-deferral gate opened — selecting the \
                 deferred prefixes"
            );
        }
        if v6_released {
            tracing::info!(
                pending = pending_v6,
                "RFC 4724 §4.1: IPv6 selection-deferral gate opened — selecting the \
                 deferred prefixes"
            );
        }
        self.step_selection();
    }

    /// Whether selecting `nlri` at release could change anything: a peer's
    /// Adj-RIB-In holds a route for it, or the Loc-RIB does (an originated
    /// route). Otherwise selection would find nothing, and the FIB, which
    /// nothing was given while deferred, has nothing for it either.
    fn selection_needed_v4(&self, nlri: &Nlri<Ipv4Addr>) -> bool {
        selection_needed(&self.rib.loc_rib, &self.adj_ribs_in, nlri)
    }

    /// IPv6 counterpart of [`selection_needed_v4`](Self::selection_needed_v4).
    fn selection_needed_v6(&self, nlri: &Nlri<Ipv6Addr>) -> bool {
        selection_needed(&self.rib.loc_rib_v6, &self.adj_ribs_in_v6, nlri)
    }

    /// After an UPDATE recorded its prefixes as pending: drops those that
    /// nothing holds any more (a withdrawal of a route never announced, or of
    /// the last route for the prefix), then [`bound_pending_selection`].
    ///
    /// [`bound_pending_selection`]: Self::bound_pending_selection
    pub(super) fn prune_deferred_selection(
        &mut self,
        nlris: &[Nlri<Ipv4Addr>],
        nlris_v6: &[Nlri<Ipv6Addr>],
    ) {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::PendingNotPruned) {
            self.bound_pending_selection();
            return;
        }
        if self.selection_deferral.v4_phase() == Phase::Deferred {
            for nlri in nlris {
                if !self.selection_needed_v4(nlri) {
                    self.selection_deferral.forget_v4(nlri);
                }
            }
        }
        if self.selection_deferral.v6_phase() == Phase::Deferred {
            for nlri in nlris_v6 {
                if !self.selection_needed_v6(nlri) {
                    self.selection_deferral.forget_v6(nlri);
                }
            }
        }
        self.bound_pending_selection();
    }

    /// Keeps each deferred family's pending set within twice the routes still
    /// held for it, plus [`PENDING_SLACK`]: past that, sweeps out the prefixes
    /// with nothing left to select (whose peer went, or whose originated route
    /// was withdrawn). A sweep costs one look per peer per pending prefix and
    /// comes only after at least as many prefixes were added, so the work per
    /// prefix added is bounded. Called wherever the pending set grows.
    pub(super) fn bound_pending_selection(&mut self) {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::PendingNotSwept) {
            return;
        }
        let (pending_v4, pending_v6) = self.selection_deferral.pending_len();
        if self.selection_deferral.v4_phase() == Phase::Deferred {
            let held = self.rib.loc_rib.len()
                + self.adj_ribs_in.values().map(AdjRibIn::len).sum::<usize>();
            if pending_v4 > 2 * held + PENDING_SLACK {
                let (loc_rib, adj) = (&self.rib.loc_rib, &self.adj_ribs_in);
                self.selection_deferral
                    .retain_v4(|n| selection_needed(loc_rib, adj, n));
            }
        }
        if self.selection_deferral.v6_phase() == Phase::Deferred {
            let held = self.rib.loc_rib_v6.len()
                + self
                    .adj_ribs_in_v6
                    .values()
                    .map(AdjRibIn::len)
                    .sum::<usize>();
            if pending_v6 > 2 * held + PENDING_SLACK {
                let (loc_rib, adj) = (&self.rib.loc_rib_v6, &self.adj_ribs_in_v6);
                self.selection_deferral
                    .retain_v6(|n| selection_needed(loc_rib, adj, n));
            }
        }
    }

    /// Whether a released family still has prefixes to select: the event
    /// loop runs [`step_selection`](Self::step_selection) until it does not.
    pub(crate) fn selection_owed(&self) -> bool {
        self.selection_deferral.selecting()
    }

    /// Selects at most [`SELECTION_STEP_PREFIXES`] pending prefixes (see
    /// [`SelectionDeferral::step_prefixes`]), or for
    /// [`SELECTION_STEP_TIME`], in prefix order, IPv4 first: one hold's work
    /// (RFC 4724 §4.1: route selection once the gate releases). A family
    /// with nothing left pending is released: every established peer is
    /// sent its table and End-of-RIB. The budget counts prefixes selected,
    /// not families looked at, so a step makes progress at any budget of at
    /// least one.
    ///
    /// Each prefix is selected from every Adj-RIB-In as it is when the step
    /// reaches it, and its forwarding is programmed in the same hold
    /// ([`select_pending_v4`](Self::select_pending_v4)). Nothing is
    /// collected for the whole table: the work of a step is bounded, and the
    /// state it leaves between steps is consistent (a prefix is either still
    /// pending, and untouched by any peer route, or selected and handled as
    /// usual).
    pub(crate) fn step_selection(&mut self) {
        if !self.selection_deferral.selecting() {
            return;
        }
        let started = Instant::now();
        #[cfg(test)]
        let unbounded = super::mutants::active(super::mutants::Mutant::SelectionInOneHold);
        #[cfg(not(test))]
        let unbounded = false;
        #[cfg(test)]
        let charge_empty = super::mutants::active(super::mutants::Mutant::EmptyFamilyChargesStep);
        #[cfg(not(test))]
        let charge_empty = false;
        let limit = self.selection_deferral.step_prefixes();
        // How many prefixes this step has selected. Only a prefix actually
        // taken out of a pending set is charged: a family with nothing
        // pending (or already released) costs nothing, so at any budget of at
        // least one every step selects a prefix of whichever family still has
        // one, or ends the selection (#570).
        let mut run = 0_usize;
        let room = |run: usize| {
            unbounded
                || (run < limit
                    && !(run > 0
                        && run.is_multiple_of(64)
                        && started.elapsed() >= SELECTION_STEP_TIME))
        };
        // Routes import policy changes alike share a record within the step.
        let mut changed = RecordSet::new();
        let mut selected_v4 = Vec::new();
        while room(run) {
            if charge_empty {
                run += 1;
            }
            let Some(nlri) = self.selection_deferral.next_v4() else {
                break;
            };
            if !charge_empty {
                run += 1;
            }
            self.select_pending_v4(nlri, &mut changed);
            selected_v4.push(nlri);
        }
        let mut selected_v6 = Vec::new();
        while room(run) {
            if charge_empty {
                run += 1;
            }
            let Some(nlri) = self.selection_deferral.next_v6() else {
                break;
            };
            if !charge_empty {
                run += 1;
            }
            self.select_pending_v6(nlri, &mut changed);
            selected_v6.push(nlri);
        }
        if !selected_v4.is_empty() {
            self.emit_route_events(&selected_v4);
        }
        if !selected_v6.is_empty() {
            self.emit_route_events_v6(&selected_v6);
        }
        let v4_done = self.selection_deferral.finish_v4();
        let v6_done = self.selection_deferral.finish_v6();
        self.catch_up_released_families(v4_done, v6_done);
    }

    /// Selects now the prefixes among `v4` and `v6` that are still pending,
    /// so that what follows (an UPDATE that names them) applies to them as to
    /// any selected prefix. No-op unless a family is selecting.
    pub(super) fn select_pending_among(&mut self, v4: &[Nlri<Ipv4Addr>], v6: &[Nlri<Ipv6Addr>]) {
        let mut changed = RecordSet::new();
        for nlri in v4 {
            if self.selection_deferral.take_v4(nlri) {
                self.select_pending_v4(*nlri, &mut changed);
            }
        }
        for nlri in v6 {
            if self.selection_deferral.take_v6(nlri) {
                self.select_pending_v6(*nlri, &mut changed);
            }
        }
    }

    /// Selects one IPv4 prefix taken out of the pending set: imports every
    /// peer's Adj-RIB-In route for it through the same pipeline an arriving
    /// UPDATE uses ([`ImportPipeline::classify_gated`]), then programs the
    /// result into the FIB.
    ///
    /// While the prefix was pending no peer route for it reached the
    /// Loc-RIB, the null-route book or the FIB, so the import starts from no
    /// peer candidate, and the FIB is given the prefix's selected state
    /// rather than a change to it. Routes import policy changed take their
    /// records from `changed`.
    fn select_pending_v4(&mut self, nlri: Nlri<Ipv4Addr>, changed: &mut RecordSet) {
        let holders: Vec<IpAddr> = self
            .adj_ribs_in
            .iter()
            .filter(|(_, adj)| adj.get(&nlri).is_some())
            .map(|(ip, _)| *ip)
            .collect();
        let oracle = Arc::clone(&self.oracle_v4);
        let no_agreement = PeerBlackhole::denied();
        for peer_ip in holders {
            let gate = self.ingress_gate(peer_ip);
            let (Some(policy), Some(raw)) = (
                self.import_policies.get(&peer_ip),
                self.adj_ribs_in
                    .get(&peer_ip)
                    .and_then(|adj| adj.get_shared(&nlri)),
            ) else {
                continue;
            };
            let blackhole = self
                .blackhole_sessions
                .get(&peer_ip)
                .unwrap_or(&no_agreement);
            let pipeline = ImportPipeline {
                policy,
                blackhole: &blackhole.v4,
            };
            let decision = pipeline.classify_gated(&gate, raw, changed);
            let _ = decision.apply(
                PeerId::from(peer_ip),
                &nlri,
                &mut Arc::make_mut(&mut self.rib).loc_rib,
                &mut self.blackholes.v4,
                &*oracle,
            );
        }
        let mut effects = RibEffects::default();
        if let Some(best) = self.rib.loc_rib.best(&nlri) {
            effects
                .best
                .push(BestPathChange::Announced(nlri, best.to_route()));
        }
        if self.blackholes.v4.is_blackholed(&nlri) {
            effects.blackhole.push(BlackholeChange::Install(nlri));
        }
        self.program_fib_v4(effects);
    }

    /// IPv6 counterpart of [`select_pending_v4`](Self::select_pending_v4).
    fn select_pending_v6(&mut self, nlri: Nlri<Ipv6Addr>, changed: &mut RecordSet) {
        let holders: Vec<IpAddr> = self
            .adj_ribs_in_v6
            .iter()
            .filter(|(_, adj)| adj.get(&nlri).is_some())
            .map(|(ip, _)| *ip)
            .collect();
        let oracle = Arc::clone(&self.oracle_v6);
        let no_agreement = PeerBlackhole::denied();
        for peer_ip in holders {
            let gate = self.ingress_gate(peer_ip);
            let (Some(policy), Some(raw)) = (
                self.import_policies_v6.get(&peer_ip),
                self.adj_ribs_in_v6
                    .get(&peer_ip)
                    .and_then(|adj| adj.get_shared(&nlri)),
            ) else {
                continue;
            };
            let blackhole = self
                .blackhole_sessions
                .get(&peer_ip)
                .unwrap_or(&no_agreement);
            let pipeline = ImportPipeline {
                policy,
                blackhole: &blackhole.v6,
            };
            let decision = pipeline.classify_gated(&gate, raw, changed);
            let _ = decision.apply(
                PeerId::from(peer_ip),
                &nlri,
                &mut Arc::make_mut(&mut self.rib).loc_rib_v6,
                &mut self.blackholes.v6,
                &*oracle,
            );
        }
        let mut effects = RibEffects::default();
        if let Some(best) = self.rib.loc_rib_v6.best(&nlri) {
            effects
                .best
                .push(BestPathChange::Announced(nlri, best.to_route()));
        }
        if self.blackholes.v6.is_blackholed(&nlri) {
            effects.blackhole.push(BlackholeChange::Install(nlri));
        }
        self.program_fib_v6(effects);
    }

    /// Sends the family's table and End-of-RIB (RFC 4724 §2) to every
    /// currently established peer, for each family that was just released.
    /// No-op for a family that was not.
    fn catch_up_released_families(&mut self, v4_released: bool, v6_released: bool) {
        if !v4_released && !v6_released {
            return;
        }
        let established: Vec<IpAddr> = self.rib.peer_types.keys().copied().collect();
        if v4_released {
            tracing::info!(
                "RFC 4724 §4.1: IPv4 selection complete — catching up established peers"
            );
            for peer_ip in &established {
                self.dump_family_v4(*peer_ip);
            }
        }
        if v6_released {
            tracing::info!(
                "RFC 4724 §4.1: IPv6 selection complete — catching up established peers"
            );
            for peer_ip in &established {
                self.dump_family_v6(*peer_ip);
            }
        }
    }

    /// The RFC 4724 §2 initial update and End-of-RIB for IPv4 unicast to
    /// `peer_ip`: starts the session's initial walk over the table and pumps
    /// (see `outbound_queue` and `pump`). The pump walks and sends what the
    /// session's queue has room for, a hold at a time; the rest follows as
    /// room frees. End-of-RIB follows the walk's last prefix.
    ///
    /// Shared by `on_established` (dump at connect time, when not deferred)
    /// and the catch-up once a deferred family is released. The two call
    /// sites are temporally exclusive by construction: a peer present in
    /// `peer_types` during the deferral window can only have gotten there by
    /// connecting during it, so it is dumped by exactly one of the two
    /// paths, never both, never neither. End-of-RIB is owed once per session
    /// and family whatever the caller.
    ///
    /// No-op if any required per-peer state is missing.
    pub(super) fn dump_family_v4(&mut self, peer_ip: IpAddr) {
        if !self.walkable_v4(peer_ip) {
            return;
        }
        let end = self.rib.loc_rib.last_best_prefix();
        // The walk adds the table to the Adj-RIB-Out a few prefixes per hold.
        // The table grows a segment at a time (ADR-071), so no hold pays for
        // moving it, and it needs no room reserved up front.
        let recent = self.recent_urgent.all();
        // Only a peer that may hold our routes stale has any use for these.
        let withdrawn = self
            .adj_ribs_out
            .get(&peer_ip)
            .filter(|adj| adj.stale_window())
            .map_or(0..0, |_| self.recent_withdrawn.all());
        if let Some(queue) = self.peer_queue(peer_ip)
            && queue.v4.start_initial_walk(end)
        {
            queue.v4.recent = recent;
            queue.v4.recent_withdrawn = withdrawn;
            self.log_limited_update(peer_ip, "ipv4", self.rib.loc_rib.best_len());
        }
        self.pump_peer(peer_ip);
        self.sync_advertised(peer_ip);
    }

    /// IPv6 counterpart of [`dump_family_v4`](Self::dump_family_v4). No-op for
    /// a peer that never negotiated the IPv6 unicast Multi-Protocol
    /// capability. End-of-RIB (RFC 4724 §2) is owed even when the IPv6 table
    /// is empty.
    pub(super) fn dump_family_v6(&mut self, peer_ip: IpAddr) {
        if !self.walkable_v6(peer_ip) {
            return;
        }
        let end = self.rib.loc_rib_v6.last_best_prefix();
        // The walk adds the table to the Adj-RIB-Out a few prefixes per hold.
        // The table grows a segment at a time (ADR-071), so no hold pays for
        // moving it, and it needs no room reserved up front.
        let recent = self.recent_urgent_v6.all();
        // Only a peer that may hold our routes stale has any use for these.
        let withdrawn = self
            .adj_ribs_out_v6
            .get(&peer_ip)
            .filter(|adj| adj.stale_window())
            .map_or(0..0, |_| self.recent_withdrawn_v6.all());
        if let Some(queue) = self.peer_queue(peer_ip)
            && queue.v6.start_initial_walk(end)
        {
            queue.v6.recent = recent;
            queue.v6.recent_withdrawn = withdrawn;
            self.log_limited_update(peer_ip, "ipv6", self.rib.loc_rib_v6.best_len());
        }
        self.pump_peer(peer_ip);
        self.sync_advertised(peer_ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether each family has left [`Phase::Deferred`]: the gate released.
    fn released(sd: &SelectionDeferral) -> (bool, bool) {
        (
            sd.v4_phase() != Phase::Deferred,
            sd.v6_phase() != Phase::Deferred,
        )
    }

    fn peer(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))
    }

    #[allow(clippy::too_many_arguments)]
    struct Fixture {
        configured: Vec<IpAddr>,
        peer_types: HashMap<IpAddr, PeerType>,
        gr_advertised_peers: HashSet<IpAddr>,
        gr_peer_restarting: HashSet<IpAddr>,
        ipv4_capable_peers: HashSet<IpAddr>,
        ipv6_capable_peers: HashSet<IpAddr>,
        eor_received: HashSet<IpAddr>,
        eor_received_v6: HashSet<IpAddr>,
    }

    impl Fixture {
        fn empty() -> Self {
            Self {
                configured: Vec::new(),
                peer_types: HashMap::new(),
                gr_advertised_peers: HashSet::new(),
                gr_peer_restarting: HashSet::new(),
                ipv4_capable_peers: HashSet::new(),
                ipv6_capable_peers: HashSet::new(),
                eor_received: HashSet::new(),
                eor_received_v6: HashSet::new(),
            }
        }

        fn recompute(&self, sd: &mut SelectionDeferral) -> (bool, bool) {
            sd.recompute(
                self.configured.iter().copied(),
                &self.peer_types,
                &self.gr_advertised_peers,
                &self.gr_peer_restarting,
                &self.ipv4_capable_peers,
                &self.ipv6_capable_peers,
                &self.eor_received,
                &self.eor_received_v6,
            )
        }
    }

    #[test]
    fn empty_configured_peer_set_releases_immediately() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let fx = Fixture::empty();
        assert_eq!(fx.recompute(&mut sd), (true, true));
        assert_eq!(released(&sd), (true, true));
    }

    #[test]
    fn unestablished_configured_peer_blocks_release() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1)); // never established
        assert_eq!(fx.recompute(&mut sd), (false, false));
        assert!(sd.v4_deferred());
        assert!(sd.v6_deferred());
    }

    #[test]
    fn established_non_gr_capable_peer_does_not_block() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External); // established
        fx.ipv4_capable_peers.insert(peer(1));
        // Not in gr_advertised_peers ⇒ excluded from the wait-set entirely.
        assert_eq!(fx.recompute(&mut sd), (true, true));
    }

    #[test]
    fn established_restarting_peer_does_not_block() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External);
        fx.ipv4_capable_peers.insert(peer(1));
        fx.gr_advertised_peers.insert(peer(1));
        fx.gr_peer_restarting.insert(peer(1)); // peer itself is restarting
        assert_eq!(fx.recompute(&mut sd), (true, true));
    }

    #[test]
    fn established_gr_capable_peer_without_eor_blocks() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External);
        fx.ipv4_capable_peers.insert(peer(1));
        fx.gr_advertised_peers.insert(peer(1));
        fx.ipv6_capable_peers.insert(peer(1)); // also part of the v6 wait-set
        // No EOR yet (either family).
        assert_eq!(fx.recompute(&mut sd), (false, false));
    }

    #[test]
    fn eor_receipt_satisfies_membership() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External);
        fx.ipv4_capable_peers.insert(peer(1));
        fx.gr_advertised_peers.insert(peer(1));
        fx.ipv6_capable_peers.insert(peer(1)); // also part of the v6 wait-set
        assert_eq!(fx.recompute(&mut sd), (false, false));

        fx.eor_received.insert(peer(1));
        assert_eq!(fx.recompute(&mut sd), (true, false));
        assert_eq!(released(&sd), (true, false));
    }

    #[test]
    fn v6_gate_excludes_peer_without_ipv6_capability() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External);
        fx.ipv4_capable_peers.insert(peer(1));
        fx.gr_advertised_peers.insert(peer(1));
        fx.eor_received.insert(peer(1));
        // No v6 EOR and not ipv6-capable — still releases v6 since this peer
        // isn't part of the v6 wait-set at all.
        assert_eq!(fx.recompute(&mut sd), (true, true));
    }

    #[test]
    fn v6_gate_blocks_until_v6_eor_for_ipv6_capable_peer() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External);
        fx.ipv4_capable_peers.insert(peer(1));
        fx.gr_advertised_peers.insert(peer(1));
        fx.ipv6_capable_peers.insert(peer(1));
        fx.eor_received.insert(peer(1));
        assert_eq!(fx.recompute(&mut sd), (true, false));
        fx.eor_received_v6.insert(peer(1));
        assert_eq!(fx.recompute(&mut sd), (false, true));
    }

    /// RFC 4724 §4.1 defers selection "for an address family" until the
    /// End-of-RIB "from all its peers"; RFC 4760 §8 keeps a family a peer did
    /// not negotiate off the session, so that peer sends no End-of-RIB for it
    /// (#426). A GR peer that negotiated IPv6 only must not hold IPv4 back.
    #[test]
    fn v4_gate_excludes_peer_without_ipv4_unicast() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1));
        fx.peer_types.insert(peer(1), PeerType::External);
        fx.gr_advertised_peers.insert(peer(1));
        fx.ipv6_capable_peers.insert(peer(1)); // IPv6 only: not ipv4-capable
        // No End-of-RIB yet for either family: IPv4 is released, IPv6 waits.
        assert_eq!(fx.recompute(&mut sd), (true, false));
        fx.eor_received_v6.insert(peer(1));
        assert_eq!(fx.recompute(&mut sd), (false, true));
    }

    #[test]
    fn force_release_overrides_unsatisfied_wait_set() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let mut fx = Fixture::empty();
        fx.configured.push(peer(1)); // never established, would block forever
        assert_eq!(fx.recompute(&mut sd), (false, false));
        assert_eq!(sd.force_release(), (true, true));
        assert_eq!(released(&sd), (true, true));
    }

    #[test]
    fn one_way_latch_survives_regressed_inputs() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let fx_empty = Fixture::empty();
        assert_eq!(fx_empty.recompute(&mut sd), (true, true));

        // A later recompute with inputs that would otherwise block (an
        // unestablished configured peer appears) must NOT re-defer.
        let mut fx_blocking = Fixture::empty();
        fx_blocking.configured.push(peer(99));
        assert_eq!(fx_blocking.recompute(&mut sd), (false, false));
        assert_eq!(released(&sd), (true, true));
    }

    #[test]
    fn disabled_has_no_pending_deadline_and_is_released() {
        let sd = SelectionDeferral::disabled();
        assert_eq!(sd.pending_deadline(), None);
        assert!(!sd.v4_deferred());
        assert!(!sd.v6_deferred());
    }

    #[test]
    fn zero_deferral_secs_constructs_pre_released() {
        let sd = SelectionDeferral::new(Instant::now(), 0);
        assert_eq!(sd.pending_deadline(), None);
        assert!(!sd.v4_deferred());
        assert!(!sd.v6_deferred());
    }

    #[test]
    fn pending_deadline_present_while_either_family_deferred() {
        let start = Instant::now();
        let mut sd = SelectionDeferral::new(start, 120);
        assert!(sd.pending_deadline().is_some());
        sd.force_release();
        assert_eq!(sd.pending_deadline(), None);
    }

    #[test]
    fn a_held_deferral_has_no_deadline_until_the_timer_starts() {
        let mut deferral = SelectionDeferral::held(10);
        assert!(deferral.v4_deferred() && deferral.v6_deferred());
        assert_eq!(deferral.pending_deadline(), None);

        let now = Instant::now();
        deferral.start_timer(now);
        deferral.start_timer(now + Duration::from_secs(5));
        assert_eq!(
            deferral.pending_deadline(),
            Some(now + Duration::from_secs(10))
        );
    }

    fn n4(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    fn announced(n: Nlri<Ipv4Addr>) -> BestPathChange<Ipv4Addr> {
        BestPathChange::Announced(n, RouteBuilder::new(n, Origin::Igp, AsPath::new()).build())
    }

    /// A prefix becomes pending only while the family is deferred: once it is
    /// selecting, a prefix the walk has passed is never held back again.
    #[test]
    fn pending_is_recorded_only_while_deferred() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        sd.defer_v4([n4("192.0.2.0/24")]);
        assert!(
            !sd.take_v4(&n4("192.0.2.0/24")),
            "nothing taken while deferred"
        );
        assert_eq!(sd.next_v4(), None, "nothing walked while deferred");
        sd.force_release();
        sd.defer_v4([n4("198.51.100.0/24")]);
        assert_eq!(sd.pending_len(), (1, 0));
        assert!(!sd.finish_v4(), "not released with a prefix pending");
        assert!(sd.take_v4(&n4("192.0.2.0/24")));
        assert!(sd.finish_v4());
        assert!(!sd.v4_deferred());
    }

    /// RFC 4724 §4.1: "no routes to update the forwarding state" before
    /// selection. Deferred: nothing reaches the FIB, and the prefixes are
    /// remembered. Selecting: only what is still pending is held. Released:
    /// everything passes.
    #[test]
    fn the_fib_gate_follows_the_phase() {
        let a = n4("192.0.2.0/24");
        let b = n4("198.51.100.0/24");
        let effects = || RibEffects {
            best: vec![announced(a), BestPathChange::Withdrawn(b)],
            blackhole: vec![BlackholeChange::Install(b)],
        };
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        let held = sd.hold_fib_v4(effects());
        assert!(held.best.is_empty() && held.blackhole.is_empty());
        assert_eq!(sd.pending_len(), (2, 0));

        sd.force_release();
        assert!(sd.take_v4(&a));
        let passed = sd.hold_fib_v4(effects());
        assert_eq!(passed.best, vec![announced(a)]);
        assert!(passed.blackhole.is_empty(), "b is still pending");

        assert!(sd.take_v4(&b));
        assert!(sd.finish_v4());
        let passed = sd.hold_fib_v4(effects());
        assert_eq!(passed.best.len(), 2);
        assert_eq!(passed.blackhole.len(), 1);
    }

    /// The walk takes pending prefixes in prefix order, and the timer has
    /// nothing to wait for once no family is deferred.
    #[test]
    fn selection_walks_in_prefix_order_and_stops_the_timer() {
        let mut sd = SelectionDeferral::new(Instant::now(), 120);
        sd.defer_v4([
            n4("198.51.100.0/24"),
            n4("192.0.2.0/24"),
            n4("192.0.2.0/25"),
        ]);
        sd.force_release();
        assert_eq!(sd.pending_deadline(), None);
        assert!(sd.selecting());
        let order: Vec<_> = std::iter::from_fn(|| sd.next_v4()).collect();
        assert_eq!(
            order,
            vec![
                n4("192.0.2.0/24"),
                n4("192.0.2.0/25"),
                n4("198.51.100.0/24")
            ]
        );
    }

    #[test]
    fn holding_with_deferral_off_defers_nothing() {
        let mut deferral = SelectionDeferral::held(0);
        deferral.start_timer(Instant::now());
        assert!(!deferral.v4_deferred() && !deferral.v6_deferred());
        assert_eq!(deferral.pending_deadline(), None);
    }
}
