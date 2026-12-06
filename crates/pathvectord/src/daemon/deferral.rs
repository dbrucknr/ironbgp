// daemon/deferral.rs — RFC 4724 §4.1 Restarting-Speaker Selection_Deferral_Timer.
#[allow(clippy::wildcard_imports)]
use super::*;
use std::time::Duration;

/// Tracks outbound-advertisement deferral for the Restarting-Speaker role
/// (RFC 4724 §4.1), independently per address family.
///
/// Scoped to **outbound advertisement only** — Loc-RIB/FIB computation is
/// unaffected — matching how BIRD implements graceful restart recovery
/// (`nest/proto.c`: "deferring export of routes to protocols until routing
/// tables are refilled") rather than the RFC's literal "defer route
/// selection" text. See `daemon/config.rs`'s `selection_deferral_time` doc
/// comment for the full rationale.
///
/// Each family releases — permanently, a one-way latch — as soon as either
/// (a) [`recompute`](Self::recompute) finds every configured, GR-capable,
/// non-restarting peer has sent that family's End-of-RIB marker, or (b)
/// [`force_release`](Self::force_release) is called (the
/// Selection_Deferral_Timer expiry path). Once released, a family never
/// re-defers even if a peer later disconnects.
pub(crate) struct SelectionDeferral {
    /// `None` when there is no timer to wait for: the feature is disabled,
    /// or the timer has yet to be started (see [`held`](Self::held)).
    deadline: Option<Instant>,
    /// How long the timer runs, for [`start_timer`](Self::start_timer).
    duration: Duration,
    v4_released: bool,
    v6_released: bool,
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
            v4_released: false,
            v6_released: false,
        }
    }

    /// Starts the timer, if there is still something to defer and it is not
    /// running.
    pub(crate) fn start_timer(&mut self, now: Instant) {
        if !(self.v4_released && self.v6_released) {
            self.deadline.get_or_insert(now + self.duration);
        }
    }

    /// Pre-released state used by `DaemonState::new()`, before `run_with`
    /// has a real `daemon_start`/config to build the armed version from.
    pub(crate) fn disabled() -> Self {
        Self {
            deadline: None,
            duration: Duration::ZERO,
            v4_released: true,
            v6_released: true,
        }
    }

    /// Deadline to sleep until, or `None` when there is nothing left to wait
    /// for (either both families already released, or the feature is
    /// disabled).
    pub(crate) fn pending_deadline(&self) -> Option<Instant> {
        if self.v4_released && self.v6_released {
            None
        } else {
            self.deadline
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
    /// Idempotent and one-way: a family already released is left untouched
    /// and always contributes `false` to the returned tuple, regardless of
    /// what the current inputs would otherwise imply.
    ///
    /// Returns `(v4 newly released this call, v6 newly released this call)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn recompute(
        &mut self,
        configured_peers: impl Iterator<Item = IpAddr>,
        peer_types: &HashMap<IpAddr, PeerType>,
        gr_advertised_peers: &HashSet<IpAddr>,
        gr_peer_restarting: &HashSet<IpAddr>,
        ipv4_capable_peers: &HashSet<IpAddr>,
        ipv6_capable_peers: &HashSet<IpAddr>,
        eor_received: &HashSet<IpAddr>,
        eor_received_v6: &HashSet<IpAddr>,
    ) -> (bool, bool) {
        if self.v4_released && self.v6_released {
            return (false, false);
        }

        let mut v4_blocked = self.v4_released; // already released ⇒ never "newly" blocks
        let mut v6_blocked = self.v6_released;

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

        let v4_transitioned = !self.v4_released && !v4_blocked;
        let v6_transitioned = !self.v6_released && !v6_blocked;
        if v4_transitioned {
            self.v4_released = true;
        }
        if v6_transitioned {
            self.v6_released = true;
        }
        (v4_transitioned, v6_transitioned)
    }

    /// Unconditional release — RFC 4724 §4.1 path (b), the
    /// Selection_Deferral_Timer expiry. Overrides an unsatisfied wait-set.
    ///
    /// Returns which families newly transitioned (already-released families
    /// contribute `false`).
    pub(crate) fn force_release(&mut self) -> (bool, bool) {
        let v4_transitioned = !self.v4_released;
        let v6_transitioned = !self.v6_released;
        self.v4_released = true;
        self.v6_released = true;
        (v4_transitioned, v6_transitioned)
    }

    pub(crate) fn v4_deferred(&self) -> bool {
        !self.v4_released
    }

    pub(crate) fn v6_deferred(&self) -> bool {
        !self.v6_released
    }
}

/// Whether `peer_ip` currently blocks release of one family (`is_v6`
/// selects v4 vs v6). See [`SelectionDeferral::recompute`]'s doc comment
/// for the membership rule this implements.
#[allow(clippy::too_many_arguments)]
fn family_blocks(
    peer_ip: IpAddr,
    is_v6: bool,
    peer_types: &HashMap<IpAddr, PeerType>,
    gr_advertised_peers: &HashSet<IpAddr>,
    gr_peer_restarting: &HashSet<IpAddr>,
    ipv4_capable_peers: &HashSet<IpAddr>,
    ipv6_capable_peers: &HashSet<IpAddr>,
    eor_received: &HashSet<IpAddr>,
    eor_received_v6: &HashSet<IpAddr>,
) -> bool {
    if !peer_types.contains_key(&peer_ip) {
        // Not yet established: unknown GR/EOR status — block conservatively,
        // bounded by the Selection_Deferral_Timer deadline.
        return true;
    }
    let negotiated = if is_v6 {
        ipv6_capable_peers
    } else {
        ipv4_capable_peers
    };
    if !negotiated.contains(&peer_ip) {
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
    let eor_set = if is_v6 { eor_received_v6 } else { eor_received };
    !eor_set.contains(&peer_ip)
}

impl DaemonState {
    /// Recomputes the RFC 4724 §4.1 selection-deferral gate after any event
    /// that could satisfy it (EOR receipt, peer establishment, permanent
    /// peer removal). For each family that newly releases, immediately
    /// catches up every currently-established peer with a full-table dump
    /// and EOR for that family — the dump `on_established` would have done
    /// at connect time had the family not been deferred then.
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
        self.catch_up_released_families(v4_released, v6_released);
    }

    /// The Selection_Deferral_Timer expiry path (RFC 4724 §4.1 path (b)):
    /// unconditionally releases both families and runs the same gate-open
    /// catch-up as [`recompute_selection_deferral`](Self::recompute_selection_deferral).
    ///
    /// Deliberately separate from calling `force_release()` followed by
    /// `recompute_selection_deferral()`: `force_release` already flips both
    /// released flags, so a subsequent `recompute()` call would see nothing
    /// left to transition and skip the catch-up entirely. Driving the
    /// catch-up directly off `force_release`'s own return value avoids that
    /// trap.
    pub(super) fn force_release_selection_deferral(&mut self) {
        let (v4_released, v6_released) = self.selection_deferral.force_release();
        self.catch_up_released_families(v4_released, v6_released);
    }

    /// Runs the RFC 4724 §2 gate-open catch-up (full dump + EOR) for each
    /// family that just transitioned from deferred to released, across
    /// every currently-established peer. No-op for a family that didn't
    /// transition this call (already released, or still deferred).
    fn catch_up_released_families(&mut self, v4_released: bool, v6_released: bool) {
        if !v4_released && !v6_released {
            return;
        }
        let established: Vec<IpAddr> = self.rib.peer_types.keys().copied().collect();
        if v4_released {
            tracing::info!(
                "RFC 4724 §4.1: IPv4 selection-deferral gate opened — \
                 catching up established peers"
            );
            for peer_ip in &established {
                self.dump_family_v4(*peer_ip);
            }
        }
        if v6_released {
            tracing::info!(
                "RFC 4724 §4.1: IPv6 selection-deferral gate opened — \
                 catching up established peers"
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
    /// and `recompute_selection_deferral`'s gate-open catch-up. The two call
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
        // Each time a hash table grows it moves every entry, in one hold (9 ms
        // at 115,000 routes, some 200 ms at 3M) and holds the old and the new
        // table at once. Reserved now, that is one allocation. See
        // `reserve_for_walk` for when the old session's table is freed.
        let table = self.rib.loc_rib.best_len();
        if let Some(adj) = self.adj_ribs_out.get_mut(&peer_ip) {
            reserve_for_walk(adj, table);
        }
        if let Some(queue) = self.peer_queue(peer_ip) {
            queue.v4.start_initial_walk(end);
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
        // Each time a hash table grows it moves every entry, in one hold (9 ms
        // at 115,000 routes, some 200 ms at 3M) and holds the old and the new
        // table at once. Reserved now, that is one allocation. See
        // `reserve_for_walk` for when the old session's table is freed.
        let table = self.rib.loc_rib_v6.best_len();
        if let Some(adj) = self.adj_ribs_out_v6.get_mut(&peer_ip) {
            reserve_for_walk(adj, table);
        }
        if let Some(queue) = self.peer_queue(peer_ip) {
            queue.v6.start_initial_walk(end);
        }
        self.pump_peer(peer_ip);
        self.sync_advertised(peer_ip);
    }
}

/// Sizes a session's Adj-RIB-Out for an initial walk over `table` best
/// prefixes, the most the walk can store (an export policy may store fewer).
///
/// `on_established` replaces the previous session's Adj-RIB-Out with an empty
/// one before any walk starts, so the old table is freed first and its memory
/// can be reused; on a Graceful Restart re-establishment too. Room already
/// there is counted, so a table that is not empty is not reserved twice.
fn reserve_for_walk<A: pathvector_types::IpAddress>(
    adj: &mut pathvector_rib::AdjRibOut<A>,
    table: usize,
) {
    adj.reserve(table.saturating_sub(adj.len()));
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(!sd.v4_deferred());
        assert!(!sd.v6_deferred());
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
        assert!(!sd.v4_deferred());
        assert!(sd.v6_deferred());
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
        assert!(!sd.v4_deferred());
        assert!(!sd.v6_deferred());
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
        assert!(!sd.v4_deferred());
        assert!(!sd.v6_deferred());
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

    #[test]
    fn holding_with_deferral_off_defers_nothing() {
        let mut deferral = SelectionDeferral::held(0);
        deferral.start_timer(Instant::now());
        assert!(!deferral.v4_deferred() && !deferral.v6_deferred());
        assert_eq!(deferral.pending_deadline(), None);
    }
}
