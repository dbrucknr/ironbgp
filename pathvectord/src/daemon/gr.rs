// daemon/gr.rs — Graceful Restart: stale-route marking, repropagation, pruning, deadline handling.
use super::gr_rules::{GrFamilies, StaleRouteVerdict, StaleRoutes};
use super::stale_timer::{Due, StaleDeadlines};
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::config::StaleRouteTime;

/// Per-daemon GR state: active windows, stale-NLRI snapshots, and peer family info.
///
/// Fields that share a key type and lifecycle: created on a session loss, read
/// on re-establishment, and removed on deadline expiry or peer removal.
pub(crate) struct GracefulRestartState {
    /// Active GR windows: `peer_ip → Instant` at which the window expires.
    ///
    /// Present while pathvectord holds stale routes from an uncleanly-terminated
    /// GR-capable peer.  Removed on re-establishment or deadline expiry.
    pub(crate) deadlines: HashMap<IpAddr, Instant>,
    /// NLRIs snapshotted from AdjRibIn at GR re-establishment time (IPv4).
    ///
    /// Routes that are not refreshed by the peer before its EOR are withdrawn on
    /// EOR receipt.  Cleared on EOR, deadline expiry, or peer removal.
    pub(crate) stale_nlri: HashMap<IpAddr, HashSet<Nlri<Ipv4Addr>>>,
    /// IPv6 counterpart of `stale_nlri` — same lifecycle, v6 NLRIs only.
    pub(crate) stale_nlri_v6: HashMap<IpAddr, HashSet<Nlri<Ipv6Addr>>>,
    /// The families the most-recent peer OPEN listed for Graceful Restart.
    ///
    /// Retained across termination so `on_terminated` knows which AFI/SAFIs the
    /// peer declared GR support for.  Cleared only on `remove_peer`.
    pub(crate) peer_families: HashMap<IpAddr, GrFamilies>,
    /// Peers whose latest OPEN set the RFC 8538 N-bit in its GracefulRestart
    /// capability, whatever Restart Time it gave.
    ///
    /// When a peer is in this set AND we advertise a non-zero `graceful_restart_time`
    /// (meaning we also have the N-bit set), a received NOTIFICATION other than
    /// `CEASE/HardReset` is treated as Unclean — the GR window opens rather than
    /// flushing routes immediately.
    pub(crate) notification_capable_peers: HashSet<IpAddr>,
    /// The IPv4 address this daemon used toward each peer in its most recent
    /// session.
    ///
    /// `RibSnapshot::local_addrs` forgets it when the session ends, but
    /// Adj-RIB-In routes outlive the session during the GR window and are
    /// re-judged by every soft reconfiguration. RFC 4271 §6.3 (a): a NEXT_HOP
    /// that "MUST NOT be the IP address of the receiving speaker" has to stay
    /// rejected for as long as the route is retained, so the ingress gate falls
    /// back to this address once the live session is gone (issue #138).
    /// Overwritten on re-establishment; cleared only on `remove_peer`.
    pub(crate) retained_local_v4: HashMap<IpAddr, Ipv4Addr>,
    /// RFC 8538 §4.1 stale timer: when each peer's stale IPv4 routes have been
    /// stale too long.
    ///
    /// Unlike `deadlines` (the Restart Time) this outlives re-establishment,
    /// and a further session loss does not restart it. An entry may outlast the
    /// last stale route; it then expires with nothing to remove.
    stale_v4: HashMap<IpAddr, StaleDeadlines<Ipv4Addr>>,
    /// IPv6 counterpart of `stale_v4`.
    stale_v6: HashMap<IpAddr, StaleDeadlines<Ipv6Addr>>,
}

impl GracefulRestartState {
    pub(crate) fn new() -> Self {
        Self {
            deadlines: HashMap::new(),
            stale_nlri: HashMap::new(),
            stale_nlri_v6: HashMap::new(),
            peer_families: HashMap::new(),
            notification_capable_peers: HashSet::new(),
            retained_local_v4: HashMap::new(),
            stale_v4: HashMap::new(),
            stale_v6: HashMap::new(),
        }
    }

    /// Remove all GR state for `peer_ip`.  Called from `remove_peer`.
    pub(crate) fn remove_peer(&mut self, peer_ip: IpAddr) {
        self.deadlines.remove(&peer_ip);
        self.stale_nlri.remove(&peer_ip);
        self.stale_nlri_v6.remove(&peer_ip);
        self.peer_families.remove(&peer_ip);
        self.notification_capable_peers.remove(&peer_ip);
        self.retained_local_v4.remove(&peer_ip);
        self.stop_stale_timer_v4(peer_ip);
        self.stop_stale_timer_v6(peer_ip);
    }

    /// Ends the timing of `peer_ip`'s stale IPv4 routes, for a caller that has
    /// removed them all.
    pub(crate) fn stop_stale_timer_v4(&mut self, peer_ip: IpAddr) {
        self.stale_v4.remove(&peer_ip);
    }

    /// IPv6 counterpart of [`stop_stale_timer_v4`](Self::stop_stale_timer_v4).
    pub(crate) fn stop_stale_timer_v6(&mut self, peer_ip: IpAddr) {
        self.stale_v6.remove(&peer_ip);
    }

    /// Earliest deadline across all active GR windows, or `None` when empty.
    pub(crate) fn earliest_deadline(&self) -> Option<Instant> {
        self.deadlines.values().copied().min()
    }

    /// Earliest stale-timer deadline of any peer, or `None` if none is armed.
    pub(crate) fn next_stale_deadline(&self) -> Option<tokio::time::Instant> {
        let v4 = self.stale_v4.values().map(StaleDeadlines::next);
        let v6 = self.stale_v6.values().map(StaleDeadlines::next);
        v4.chain(v6).min()
    }

    /// Drain all peers whose deadline has passed.  Returns their addresses.
    pub(crate) fn drain_expired(&mut self, now: Instant) -> Vec<IpAddr> {
        let mut expired = Vec::new();
        self.deadlines.retain(|ip, &mut d| {
            if d <= now {
                expired.push(*ip);
                false
            } else {
                true
            }
        });
        expired
    }
}

/// `adj_rib_in`'s prefixes in address order. The Adj-RIB-In iterates in hash
/// order; propagating in address order keeps the Loc-RIB and Adj-RIB-Out
/// lookups that follow cache-friendly (measured: ~25 % faster stale marking at
/// 60 000 prefixes than propagating in hash order).
pub(super) fn sorted_nlris<A: pathvector_types::IpAddress>(
    adj_rib_in: &AdjRibIn<A>,
) -> Vec<Nlri<A>> {
    let mut nlris: Vec<Nlri<A>> = adj_rib_in.routes().map(|(n, _)| *n).collect();
    nlris.sort_unstable();
    nlris
}

/// Arms or carries over the stale timer of one family as a session loss is
/// about to mark `adj_rib_in` stale.
fn arm_stale_timer<A: pathvector_types::IpAddress>(
    timers: &mut HashMap<IpAddr, StaleDeadlines<A>>,
    peer_ip: IpAddr,
    adj_rib_in: Option<&AdjRibIn<A>>,
    deadline: tokio::time::Instant,
) {
    let previous = timers.remove(&peer_ip);
    if let Some(adj_rib_in) = adj_rib_in.filter(|adj| !adj.is_empty()) {
        let next = StaleDeadlines::after_loss(previous, &still_stale(adj_rib_in), deadline);
        timers.insert(peer_ip, next);
    }
}

/// Takes from `timers` what is due at `now`, per peer.
fn take_due<A: pathvector_types::IpAddress>(
    timers: &mut HashMap<IpAddr, StaleDeadlines<A>>,
    now: tokio::time::Instant,
) -> Vec<(IpAddr, Due<A>)> {
    let peers: Vec<IpAddr> = timers
        .iter()
        .filter(|(_, times)| times.next() <= now)
        .map(|(peer, _)| *peer)
        .collect();
    peers
        .into_iter()
        .filter_map(|peer| {
            let (due, rest) = timers.remove(&peer)?.expire(now);
            if let Some(rest) = rest {
                timers.insert(peer, rest);
            }
            due.map(|due| (peer, due))
        })
        .collect()
}

/// The prefixes `due` names that are still stale in `adj_rib_in`.
fn expired_routes<A: pathvector_types::IpAddress>(
    adj_rib_in: Option<&AdjRibIn<A>>,
    due: &Due<A>,
) -> HashSet<Nlri<A>> {
    let mut stale = adj_rib_in.map(still_stale).unwrap_or_default();
    if let Due::Listed(listed) = due {
        stale.retain(|nlri| listed.contains(nlri));
    }
    stale
}

/// The prefixes in `adj_rib_in` that are still marked stale.
fn still_stale<A: pathvector_types::IpAddress>(adj_rib_in: &AdjRibIn<A>) -> HashSet<Nlri<A>> {
    adj_rib_in
        .routes()
        .filter(|(_, route)| route.staleness.is_stale())
        .map(|(nlri, _)| *nlri)
        .collect()
}

impl DaemonState {
    /// Sets `peer_ip`'s configured stale time.
    pub(crate) fn set_stale_route_time(&mut self, peer_ip: IpAddr, time: StaleRouteTime) {
        self.stale_route_times.insert(peer_ip, time);
    }

    /// Starts the RFC 8538 §4.1 stale timer for the routes this session loss is
    /// making stale. Call it before they are marked: a route stale already
    /// keeps the deadline it has.
    pub(super) fn arm_stale_timers(&mut self, peer_ip: IpAddr, do_v4: bool, do_v6: bool) {
        let time = self
            .stale_route_times
            .get(&peer_ip)
            .copied()
            .unwrap_or_default();
        let Some(limit) = time.limit() else {
            return;
        };
        let deadline = tokio::time::Instant::now() + limit;
        if do_v4 {
            let adj = self.adj_ribs_in.get(&peer_ip);
            arm_stale_timer(&mut self.gr.stale_v4, peer_ip, adj, deadline);
        }
        if do_v6 {
            let adj = self.adj_ribs_in_v6.get(&peer_ip);
            arm_stale_timer(&mut self.gr.stale_v6, peer_ip, adj, deadline);
        }
    }

    /// RFC 8538 §4.1: removes the routes that have been stale for their peer's
    /// stale time at `now`, whether or not the session is back.
    pub(crate) fn on_stale_timer(&mut self, now: tokio::time::Instant) {
        for (peer_ip, due) in take_due(&mut self.gr.stale_v4, now) {
            let expired = expired_routes(self.adj_ribs_in.get(&peer_ip), &due);
            if expired.is_empty() {
                continue;
            }
            tracing::warn!(
                peer = %peer_ip,
                withdrawn = expired.len(),
                "stale timer expired — removing stale IPv4 routes (RFC 8538 §4.1)"
            );
            if let Some(awaited) = self.gr.stale_nlri.get_mut(&peer_ip) {
                awaited.retain(|nlri| !expired.contains(nlri));
            }
            self.prune_stale_nlri(peer_ip, &expired);
            self.after_stale_routes_expired(peer_ip);
        }
        for (peer_ip, due) in take_due(&mut self.gr.stale_v6, now) {
            let expired = expired_routes(self.adj_ribs_in_v6.get(&peer_ip), &due);
            if expired.is_empty() {
                continue;
            }
            tracing::warn!(
                peer = %peer_ip,
                withdrawn = expired.len(),
                "stale timer expired — removing stale IPv6 routes (RFC 8538 §4.1)"
            );
            if let Some(awaited) = self.gr.stale_nlri_v6.get_mut(&peer_ip) {
                awaited.retain(|nlri| !expired.contains(nlri));
            }
            self.prune_stale_nlri_v6(peer_ip, &expired);
            self.after_stale_routes_expired(peer_ip);
        }
    }

    /// Brings what is reported about `peer_ip` up to date.
    fn after_stale_routes_expired(&mut self, peer_ip: IpAddr) {
        // A session that is down has no received-prefix count.
        if self.rib.peer_types.contains_key(&peer_ip) {
            self.sync_received(peer_ip);
        }
        let _ = self.peer_tx.send(proto::PeerEvent {
            r#type: proto::PeerEventType::Changed as i32,
            peer: None,
        });
    }

    /// RFC 8538 §2: both speakers set the "N" bit for `peer_ip`'s session.
    ///
    /// We set it whenever our Graceful Restart time is not zero
    /// (`build_local_capabilities`).
    pub(super) fn n_bit_exchanged(&self, peer_ip: IpAddr) -> bool {
        let we_set_it = self.config_capabilities.iter().any(|c| {
            matches!(c,
                Capability::GracefulRestart { restart_flags, restart_time, .. }
                if *restart_time > 0 && restart_flags & 0x04 != 0)
        });
        we_set_it && self.gr.notification_capable_peers.contains(&peer_ip)
    }

    /// Marks `peer_ip`'s retained routes stale and re-imports them through the
    /// same pipeline an arriving UPDATE uses (RFC 4724 §4.2).
    ///
    /// The Adj-RIB-In holds routes *before* import policy, so "retain" cannot
    /// mean "reinstall what is stored": that would admit policy-rejected
    /// routes, drop LOCAL_PREF/OTC/next-hop rewrites, and turn BLACKHOLE
    /// requests into unicast routes (issue #82). RFC 4724 §4.2 only requires
    /// the Receiving Speaker to "retain the routes received from the peer"
    /// and "mark them as stale"; it does not exempt them from eligibility
    /// (RFC 4271 §9.1.1–§9.1.2), and RFC 8538 §4.1 leaves that unchanged. So
    /// the routes are marked in place ([`AdjRibIn::mark_all_stale`]) and then
    /// each is re-classified by [`ImportPipeline::classify_gated`] — gate,
    /// BLACKHOLE agreement, import policy — which yields the post-policy
    /// candidate (now carrying the stale mark), a retained authorized
    /// blackhole, or an ineligible route that stays out. `gate` is built by
    /// the caller before session teardown forgets the local address.
    ///
    /// Only this peer's prefixes are re-propagated, not the whole table.
    pub(super) fn mark_stale_and_repropagate(
        &mut self,
        peer_ip: IpAddr,
        do_v4: bool,
        do_v6: bool,
        gate: &IngressGate,
    ) {
        // v4 ─────────────────────────────────────────────────────────────────
        if do_v4 {
            let marked = self
                .adj_ribs_in
                .get_mut(&peer_ip)
                .map_or(0, AdjRibIn::mark_all_stale);
            if marked > 0 {
                let affected = sorted_nlris(&self.adj_ribs_in[&peer_ip]);
                if let Some(effects) = self.reimport_peer_v4(peer_ip, gate) {
                    self.program_fib_v4(effects);
                }
                self.repropagate_peer_prefixes_v4(peer_ip, &affected);
                self.emit_route_events(&affected);
            }
        }

        // v6 ─────────────────────────────────────────────────────────────────
        if do_v6 {
            let marked = self
                .adj_ribs_in_v6
                .get_mut(&peer_ip)
                .map_or(0, AdjRibIn::mark_all_stale);
            if marked > 0 {
                let affected = sorted_nlris(&self.adj_ribs_in_v6[&peer_ip]);
                if let Some(effects) = self.reimport_peer_v6(peer_ip, gate) {
                    self.program_fib_v6(effects);
                }
                self.repropagate_peer_prefixes_v6(peer_ip, &affected);
                self.emit_route_events_v6(&affected);
            }
        }
    }

    /// Applies [`stale_routes_on_reestablishment`]'s verdict to the routes
    /// retained from `peer_ip`: a kept family's routes are recorded to await
    /// its End-of-RIB, a removed family's leave every table at once.
    ///
    /// Everything in the Adj-RIB-In is stale here: no UPDATE has been accepted
    /// since the session loss marked it. Only the peer's own prefixes are
    /// visited.
    ///
    /// [`stale_routes_on_reestablishment`]: super::gr_rules::stale_routes_on_reestablishment
    pub(super) fn apply_stale_route_verdict(
        &mut self,
        peer_ip: IpAddr,
        verdict: StaleRouteVerdict,
    ) {
        let held_v4 = self.adj_ribs_in.get(&peer_ip).map_or(0, AdjRibIn::len);
        let held_v6 = self.adj_ribs_in_v6.get(&peer_ip).map_or(0, AdjRibIn::len);
        match verdict.ipv4_unicast {
            StaleRoutes::KeepUntilEndOfRib => {
                if held_v4 > 0 {
                    let awaited = self.adj_ribs_in[&peer_ip]
                        .routes()
                        .map(|(n, _)| *n)
                        .collect();
                    self.gr.stale_nlri.insert(peer_ip, awaited);
                }
            }
            StaleRoutes::Remove => self.flush_family_v4(peer_ip),
        }
        match verdict.ipv6_unicast {
            StaleRoutes::KeepUntilEndOfRib => {
                if held_v6 > 0 {
                    let awaited = self.adj_ribs_in_v6[&peer_ip]
                        .routes()
                        .map(|(n, _)| *n)
                        .collect();
                    self.gr.stale_nlri_v6.insert(peer_ip, awaited);
                }
            }
            StaleRoutes::Remove => self.flush_family_v6(peer_ip),
        }
        tracing::info!(
            peer = %peer_ip,
            held_v4,
            held_v6,
            ipv4 = ?verdict.ipv4_unicast,
            ipv6 = ?verdict.ipv6_unicast,
            "peer re-established within GR window (RFC 4724 §4.2)"
        );
    }

    /// Propagates the IPv4 best-path changes a peer's own prefixes caused
    /// (stale re-import, or a flushed family) to the other peers. `affected`
    /// is the peer's own prefixes — the only ones that can have changed.
    pub(super) fn repropagate_peer_prefixes_v4(
        &mut self,
        peer_ip: IpAddr,
        affected: &[Nlri<Ipv4Addr>],
    ) {
        let other_peers: Vec<IpAddr> = self
            .rib
            .peer_types
            .keys()
            .copied()
            .filter(|&ip| ip != peer_ip)
            .collect();
        let local_as = self.rib.local_as;
        let public_as = self.rib.confederation_id.unwrap_or(local_as);
        let local_bgp_id = self.rib.local_bgp_id;
        let v4_deferred = self.selection_deferral.v4_deferred();
        for other_ip in other_peers {
            let other_type = self
                .rib
                .peer_types
                .get(&other_ip)
                .copied()
                .unwrap_or(PeerType::External);
            let Some(export_policy) = self.export_policies.get(&other_ip) else {
                continue;
            };
            let Some(adj_rib_out) = self.adj_ribs_out.get_mut(&other_ip) else {
                continue;
            };
            if !self.update_senders.contains_key(&other_ip) {
                continue;
            }
            let local_next_hop = self
                .rib
                .local_addrs
                .get(&other_ip)
                .and_then(|a| match a {
                    IpAddr::V4(v4) => Some(*v4),
                    IpAddr::V6(_) => None,
                })
                .unwrap_or(local_bgp_id);
            let other_next_hop_treatment = self.rib.next_hop_treatment_v4(&other_ip);
            let decisions: Vec<PrefixDecision> = affected
                .iter()
                .map(|&nlri| {
                    propagate_prefix(
                        nlri,
                        &self.rib.loc_rib,
                        adj_rib_out,
                        &self.rib.rr_clients,
                        export_policy,
                        other_type,
                        local_as,
                        public_as,
                        local_next_hop,
                        other_next_hop_treatment,
                        v4_deferred,
                    )
                })
                .collect();
            self.send_decisions(other_ip, decisions);
            self.sync_advertised(other_ip);
        }
    }

    /// IPv6 counterpart of [`repropagate_peer_prefixes_v4`](Self::repropagate_peer_prefixes_v4).
    pub(super) fn repropagate_peer_prefixes_v6(
        &mut self,
        peer_ip: IpAddr,
        affected: &[Nlri<Ipv6Addr>],
    ) {
        let other_peers: Vec<IpAddr> = self
            .rib
            .peer_types
            .keys()
            .copied()
            .filter(|&ip| ip != peer_ip)
            .collect();
        let local_as = self.rib.local_as;
        let public_as = self.rib.confederation_id.unwrap_or(local_as);
        let local_ipv6 = self.rib.local_ipv6;
        let v6_deferred = self.selection_deferral.v6_deferred();
        for other_ip in other_peers {
            if !self.ipv6_capable_peers.contains(&other_ip) {
                continue;
            }
            let other_type = self
                .rib
                .peer_types
                .get(&other_ip)
                .copied()
                .unwrap_or(PeerType::External);
            let Some(export_policy_v6) = self.export_policies_v6.get(&other_ip) else {
                continue;
            };
            let Some(adj_rib_out_v6) = self.adj_ribs_out_v6.get_mut(&other_ip) else {
                continue;
            };
            if !self.update_senders.contains_key(&other_ip) {
                continue;
            }
            let other_next_hop_treatment = self.rib.next_hop_treatment_v6(&other_ip);
            let decisions_v6: Vec<PrefixDecisionV6> = affected
                .iter()
                .map(|&nlri| {
                    propagate_prefix_v6(
                        nlri,
                        &self.rib.loc_rib_v6,
                        adj_rib_out_v6,
                        &self.rib.rr_clients,
                        export_policy_v6,
                        other_type,
                        local_as,
                        public_as,
                        local_ipv6,
                        other_next_hop_treatment,
                        v6_deferred,
                    )
                })
                .collect();
            self.send_decisions_v6(other_ip, decisions_v6);
            self.sync_advertised(other_ip);
        }
    }

    /// Deletes `peer_ip`'s routes that are still marked stale in the given
    /// families, leaving those it has refreshed.
    ///
    /// RFC 4724 §4.2, as replaced by RFC 8538 §4.1, requires this on a
    /// consecutive restart when the "N" bit has not been exchanged. Call it
    /// before [`mark_stale_and_repropagate`](Self::mark_stale_and_repropagate)
    /// marks the survivors.
    pub(super) fn delete_still_stale_routes(&mut self, peer_ip: IpAddr, do_v4: bool, do_v6: bool) {
        if do_v4 {
            let stale = self.adj_ribs_in.get(&peer_ip).map(still_stale);
            if let Some(stale) = stale.filter(|s| !s.is_empty()) {
                self.prune_stale_nlri(peer_ip, &stale);
            }
        }
        if do_v6 {
            let stale = self.adj_ribs_in_v6.get(&peer_ip).map(still_stale);
            if let Some(stale) = stale.filter(|s| !s.is_empty()) {
                self.prune_stale_nlri_v6(peer_ip, &stale);
            }
        }
    }

    /// Withdraw a set of NLRIs held as stale during a peer's GR window.
    ///
    /// Called either on EOR receipt (peer re-established and re-advertised its
    /// full table) or by [`delete_still_stale_routes`](Self::delete_still_stale_routes).
    /// Withdraws each NLRI from AdjRibIn and LocRib, then propagates the
    /// resulting best-path changes to all established peers.
    pub(super) fn prune_stale_nlri(&mut self, peer_ip: IpAddr, stale: &HashSet<Nlri<Ipv4Addr>>) {
        let stale_peer = PeerId::from(peer_ip);
        let prev_prefixes: Vec<Nlri<Ipv4Addr>> = stale.iter().copied().collect();

        // RFC 4724 §4.2: stale routes the peer did not refresh before its
        // End-of-RIB "MUST be deleted". They leave the Adj-RIB-In, the Loc-RIB
        // and — for an authorized BLACKHOLE request, which has no Loc-RIB
        // entry — the null-route book, so no kernel null route outlives the
        // route that justified it.
        let oracle = Arc::clone(&self.oracle_v4);
        let effects = retire_routes(
            stale_peer,
            stale.iter().copied(),
            self.adj_ribs_in.get_mut(&peer_ip),
            &mut Arc::make_mut(&mut self.rib).loc_rib,
            &mut self.blackholes.v4,
            &*oracle,
        );
        self.program_fib_v4(effects);

        // The peer itself too, if its session is back: a route that takes over
        // from its stale one was held from it by split horizon until now.
        let established: Vec<IpAddr> = self.rib.peer_types.keys().copied().collect();

        let local_as = self.rib.local_as;
        let public_as = self.rib.confederation_id.unwrap_or(local_as);
        let local_bgp_id = self.rib.local_bgp_id;
        let v4_deferred = self.selection_deferral.v4_deferred();
        for other_ip in established {
            let other_type = self
                .rib
                .peer_types
                .get(&other_ip)
                .copied()
                .unwrap_or(PeerType::External);
            let Some(export_policy) = self.export_policies.get(&other_ip) else {
                continue;
            };
            let Some(adj_rib_out) = self.adj_ribs_out.get_mut(&other_ip) else {
                continue;
            };
            if !self.update_senders.contains_key(&other_ip) {
                continue;
            }
            let local_next_hop = self
                .rib
                .local_addrs
                .get(&other_ip)
                .and_then(|a| match a {
                    IpAddr::V4(v4) => Some(*v4),
                    IpAddr::V6(_) => None,
                })
                .unwrap_or(local_bgp_id);
            let other_next_hop_treatment = self.rib.next_hop_treatment_v4(&other_ip);
            let decisions: Vec<PrefixDecision> = stale
                .iter()
                .map(|&nlri| {
                    propagate_prefix(
                        nlri,
                        &self.rib.loc_rib,
                        adj_rib_out,
                        &self.rib.rr_clients,
                        export_policy,
                        other_type,
                        local_as,
                        public_as,
                        local_next_hop,
                        other_next_hop_treatment,
                        v4_deferred,
                    )
                })
                .collect();
            self.send_decisions(other_ip, decisions);
            self.sync_advertised(other_ip);
        }
        self.emit_route_events(&prev_prefixes);
    }

    /// IPv6 counterpart of `prune_stale_nlri` — same semantics for IPv6 NLRIs.
    pub(super) fn prune_stale_nlri_v6(&mut self, peer_ip: IpAddr, stale: &HashSet<Nlri<Ipv6Addr>>) {
        let stale_peer = PeerId::from(peer_ip);

        // Same sweep as `prune_stale_nlri` (RFC 4724 §4.2).
        let oracle = Arc::clone(&self.oracle_v6);
        let effects = retire_routes(
            stale_peer,
            stale.iter().copied(),
            self.adj_ribs_in_v6.get_mut(&peer_ip),
            &mut Arc::make_mut(&mut self.rib).loc_rib_v6,
            &mut self.blackholes.v6,
            &*oracle,
        );
        self.program_fib_v6(effects);

        // As in `prune_stale_nlri`, the peer itself is included.
        let established: Vec<IpAddr> = self.rib.peer_types.keys().copied().collect();

        let local_as = self.rib.local_as;
        let public_as = self.rib.confederation_id.unwrap_or(local_as);
        let local_ipv6 = self.rib.local_ipv6;
        let v6_deferred = self.selection_deferral.v6_deferred();
        for other_ip in established {
            let other_type = self
                .rib
                .peer_types
                .get(&other_ip)
                .copied()
                .unwrap_or(PeerType::External);
            if !self.ipv6_capable_peers.contains(&other_ip) {
                continue;
            }
            let Some(export_policy_v6) = self.export_policies_v6.get(&other_ip) else {
                continue;
            };
            let Some(adj_rib_out_v6) = self.adj_ribs_out_v6.get_mut(&other_ip) else {
                continue;
            };
            if !self.update_senders.contains_key(&other_ip) {
                continue;
            }
            let other_next_hop_treatment = self.rib.next_hop_treatment_v6(&other_ip);
            let decisions_v6: Vec<PrefixDecisionV6> = stale
                .iter()
                .map(|&nlri| {
                    propagate_prefix_v6(
                        nlri,
                        &self.rib.loc_rib_v6,
                        adj_rib_out_v6,
                        &self.rib.rr_clients,
                        export_policy_v6,
                        other_type,
                        local_as,
                        public_as,
                        local_ipv6,
                        other_next_hop_treatment,
                        v6_deferred,
                    )
                })
                .collect();
            self.send_decisions_v6(other_ip, decisions_v6);
            self.sync_advertised(other_ip);
        }
        let affected: Vec<Nlri<Ipv6Addr>> = stale.iter().copied().collect();
        self.emit_route_events_v6(&affected);
    }

    /// Flush stale routes held during GR deadline expiry.
    ///
    /// Called from the event loop when a peer's GR window expires without
    /// re-establishment.  Equivalent to a clean `on_terminated` flush for
    /// just the stale NLRIs.
    pub(crate) fn on_gr_deadline_expired(&mut self, peer_ip: IpAddr) {
        let expired_peer = PeerId::from(peer_ip);
        tracing::warn!(
            peer = %peer_ip,
            "GR restart window expired — flushing stale routes"
        );
        // Remove any stale tracking (re-establishment was not attempted).
        self.gr.stale_nlri.remove(&peer_ip);
        self.gr.stale_nlri_v6.remove(&peer_ip);
        self.gr.stop_stale_timer_v4(peer_ip);
        self.gr.stop_stale_timer_v6(peer_ip);
        // Clear AdjRibIn and flush LocRib exactly as on_terminated does.
        if let Some(ari) = self.adj_ribs_in.get_mut(&peer_ip) {
            ari.clear();
        }
        if let Some(ari) = self.adj_ribs_in_v6.get_mut(&peer_ip) {
            ari.clear();
        }
        let prev_prefixes: Vec<Nlri<Ipv4Addr>> =
            self.rib.loc_rib.best_routes().map(|(n, _)| n).collect();
        let prev_prefixes_v6: Vec<Nlri<Ipv6Addr>> =
            self.rib.loc_rib_v6.best_routes().map(|(n, _)| n).collect();
        // The Loc-RIB withdrawals and the peer's blackhole claims leave the
        // FIB together, so a prefix another peer still holds as a blackhole
        // keeps its null route and one nobody holds loses it.
        let fx_v4 = RibEffects {
            best: self.rib_withdraw_peer_v4(&expired_peer),
            blackhole: self.blackholes.v4.release_peer(expired_peer),
        };
        let fx_v6 = RibEffects {
            best: self.rib_withdraw_peer_v6(&expired_peer),
            blackhole: self.blackholes.v6.release_peer(expired_peer),
        };
        let changed_v6 = changed_nlris(&fx_v6.best);
        self.program_fib_v4(fx_v4);
        self.program_fib_v6(fx_v6);
        // Reset AdjRibOut for a clean reconnect.
        let cfg_pt = self
            .peer_config_types
            .get(&peer_ip)
            .copied()
            .unwrap_or(PeerType::External);
        let (new_aro, new_aro_v6) =
            make_adj_ribs_out_pair(expired_peer, cfg_pt, self.rib.reflector_cluster_id());
        if let Some(aro) = self.adj_ribs_out.get_mut(&peer_ip) {
            *aro = new_aro;
        }
        if let Some(aro) = self.adj_ribs_out_v6.get_mut(&peer_ip) {
            *aro = new_aro_v6;
        }
        // Propagate to established peers.
        let other_peers: Vec<IpAddr> = self
            .rib
            .peer_types
            .keys()
            .copied()
            .filter(|&ip| ip != peer_ip)
            .collect();
        let local_as = self.rib.local_as;
        let public_as = self.rib.confederation_id.unwrap_or(local_as);
        let local_bgp_id = self.rib.local_bgp_id;
        let v4_deferred = self.selection_deferral.v4_deferred();
        for other_ip in other_peers {
            let other_type = self
                .rib
                .peer_types
                .get(&other_ip)
                .copied()
                .unwrap_or(PeerType::External);
            let Some(export_policy) = self.export_policies.get(&other_ip) else {
                continue;
            };
            let Some(adj_rib_out) = self.adj_ribs_out.get_mut(&other_ip) else {
                continue;
            };
            if !self.update_senders.contains_key(&other_ip) {
                continue;
            }
            let other_next_hop_treatment = self.rib.next_hop_treatment_v4(&other_ip);
            let local_next_hop = self
                .rib
                .local_addrs
                .get(&other_ip)
                .and_then(|a| match a {
                    IpAddr::V4(v4) => Some(*v4),
                    IpAddr::V6(_) => None,
                })
                .unwrap_or(local_bgp_id);
            let decisions: Vec<PrefixDecision> = prev_prefixes
                .iter()
                .map(|&nlri| {
                    propagate_prefix(
                        nlri,
                        &self.rib.loc_rib,
                        adj_rib_out,
                        &self.rib.rr_clients,
                        export_policy,
                        other_type,
                        local_as,
                        public_as,
                        local_next_hop,
                        other_next_hop_treatment,
                        v4_deferred,
                    )
                })
                .collect();
            self.send_decisions(other_ip, decisions);
            self.sync_advertised(other_ip);
        }

        // IPv6 counterpart of the v4 re-propagation loop above — mirrors
        // `prune_stale_nlri_v6`'s shape. Without this, other peers never
        // received a BGP WITHDRAW for IPv6 routes that were only reachable
        // via the expired peer, even though the kernel FIB and this
        // daemon's own Loc-RIB were already correct (see TODO.md item 6).
        let other_peers_v6: Vec<IpAddr> = self
            .rib
            .peer_types
            .keys()
            .copied()
            .filter(|&ip| ip != peer_ip)
            .collect();
        let local_ipv6 = self.rib.local_ipv6;
        let v6_deferred = self.selection_deferral.v6_deferred();
        for other_ip in other_peers_v6 {
            if !self.ipv6_capable_peers.contains(&other_ip) {
                continue;
            }
            let other_type = self
                .rib
                .peer_types
                .get(&other_ip)
                .copied()
                .unwrap_or(PeerType::External);
            let Some(export_policy_v6) = self.export_policies_v6.get(&other_ip) else {
                continue;
            };
            let Some(adj_rib_out_v6) = self.adj_ribs_out_v6.get_mut(&other_ip) else {
                continue;
            };
            if !self.update_senders.contains_key(&other_ip) {
                continue;
            }
            let other_next_hop_treatment = self.rib.next_hop_treatment_v6(&other_ip);
            let decisions_v6: Vec<PrefixDecisionV6> = prev_prefixes_v6
                .iter()
                .map(|&nlri| {
                    propagate_prefix_v6(
                        nlri,
                        &self.rib.loc_rib_v6,
                        adj_rib_out_v6,
                        &self.rib.rr_clients,
                        export_policy_v6,
                        other_type,
                        local_as,
                        public_as,
                        local_ipv6,
                        other_next_hop_treatment,
                        v6_deferred,
                    )
                })
                .collect();
            self.send_decisions_v6(other_ip, decisions_v6);
            self.sync_advertised(other_ip);
        }

        self.emit_route_events(&prev_prefixes);
        self.emit_route_events_v6(&changed_v6);
        let _ = self.peer_tx.send(proto::PeerEvent {
            r#type: proto::PeerEventType::Changed as i32,
            peer: None,
        });
    }
}
