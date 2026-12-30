// daemon/own_addresses.rs — received routes whose next hop is this host (#318).
//
// RFC 4271 §6.3: the NEXT_HOP "MUST NOT be the IP address of the receiving
// speaker"; otherwise "the route SHOULD be ignored". A speaker has more
// addresses than the one on the session, and they come and go while routes
// that name them are held. `IngressGate` gives the verdict from the addresses
// kept here; when they change, the routes whose verdict changed are imported
// again from the Adj-RIB-In, which keeps ineligible routes for this. Finding
// them takes a walk of every received route, done in bounded holds.
//
// Only received routes: one originated here is normally advertised with an
// address of this host, and only installing it is ruled out (§5.1.3), which
// `crate::fib` sees to for both.
use ironbgp_sys::fib::OwnAddresses;

use super::deferral::Phase;
use super::fib::{FIB_RECOMPUTE_PREFIXES, FIB_RECOMPUTE_TIME};
use super::import::{ImportDecision, ImportEffect};
#[allow(clippy::wildcard_imports)]
use super::*;

/// The host's addresses as last read, and the walk a change of them left to do.
#[derive(Default)]
pub(crate) struct OwnAddressWatch {
    current: Arc<OwnAddresses>,
    /// `None` where the host's addresses are not known (not Linux).
    read: Option<Box<dyn Fn() -> OwnAddresses + Send + Sync>>,
    walk: Option<Walk>,
    /// Whether the walk had the last turn.
    had_turn: bool,
}

/// A walk of every received route, for those whose next hop became, or is no
/// longer, this host.
///
/// A route has the verdict of the addresses at its arrival, or at a visit of
/// this walk. The walk imports again each route it visits whose next hop is in
/// `changed`, with the addresses of that time, so at its end every route has
/// the verdict of the current ones:
///
/// - `changed` holds every address that was, at any time since the first change
///   the walk is for, the host's by one reading and not by the next. A change
///   during the walk is added to it and starts the walk again, so what was
///   visited, what was not, and what arrived in between are all covered.
/// - A route that arrives, is replaced or withdrawn during the walk needs no
///   visit: it is judged, or gone, at once. So does a session's end or start,
///   and a peer's removal: whatever arrives after it is judged on arrival.
/// - A route held throughout is visited ([`AdjRibIn::part`]).
struct Walk {
    changed: OwnAddresses,
    /// The peers still to do, the one being walked last.
    peers: Vec<IpAddr>,
    /// The next part of that peer's table, IPv4's and then IPv6's.
    v6: bool,
    part: usize,
    /// Those of the last part read that are to be imported again: at most a
    /// part's worth.
    found_v4: Vec<Nlri<Ipv4Addr>>,
    found_v6: Vec<Nlri<Ipv6Addr>>,
    imported: usize,
}

impl Walk {
    fn new(changed: OwnAddresses, peers: Vec<IpAddr>) -> Self {
        Self {
            changed,
            peers,
            v6: false,
            part: 0,
            found_v4: Vec::new(),
            found_v6: Vec::new(),
            imported: 0,
        }
    }

    /// Past the last part of a table: on to the next.
    fn next_table(&mut self) {
        self.part = 0;
        if self.v6 {
            self.peers.pop();
        }
        self.v6 = !self.v6;
    }
}

/// What one hold may still do: [`FIB_RECOMPUTE_PREFIXES`] routes read or
/// imported, and [`FIB_RECOMPUTE_TIME`]. The first piece of work is always
/// allowed, so every hold makes progress.
struct Budget {
    started: Instant,
    done: usize,
    /// Mutants.
    unbounded_reads: bool,
    unbounded_imports: bool,
}

impl Budget {
    fn spent(&self, more: usize) -> bool {
        self.done > 0
            && (self.done + more > FIB_RECOMPUTE_PREFIXES
                || self.started.elapsed() >= FIB_RECOMPUTE_TIME)
    }

    /// Whether to read a part of `routes` routes.
    fn read(&mut self, routes: usize) -> bool {
        let go = self.unbounded_reads || !self.spent(routes);
        // A part with nothing in it is work too.
        self.done += if go { routes.max(1) } else { 0 };
        go
    }

    /// Whether to import one more.
    fn import(&mut self) -> bool {
        let go = self.unbounded_imports || !self.spent(1);
        self.done += usize::from(go);
        go
    }
}

impl OwnAddressWatch {
    pub(super) fn current(&self) -> &Arc<OwnAddresses> {
        &self.current
    }

    pub(super) fn owes_import(&self) -> bool {
        self.walk.is_some()
    }

    /// Whether this turn is the walk's, if selection has work too: every other
    /// one is.
    pub(super) fn take_turn(&mut self) -> bool {
        self.had_turn = !self.had_turn;
        self.had_turn
    }
}

/// The address `IngressGate` judges a next hop by.
fn judged_by(next_hop: Option<&NextHop>) -> Option<IpAddr> {
    Some(match *next_hop? {
        NextHop::V4(a) => a.into(),
        NextHop::V6(a) | NextHop::V6WithLinkLocal { global: a, .. } => a.into(),
    })
}

/// Reads one part of `table` into `found`: the routes whose next hop is in
/// `changed`. `None` past the last part, `Some(false)` if `budget` is spent.
fn read_part<A: ironbgp_types::IpAddress>(
    table: Option<&AdjRibIn<A>>,
    part: usize,
    changed: &OwnAddresses,
    budget: &mut Budget,
    found: &mut Vec<Nlri<A>>,
) -> Option<bool> {
    let routes = table?.part(part)?;
    if !budget.read(routes.len()) {
        return Some(false);
    }
    found.extend(
        routes
            .filter(|(_, r)| judged_by(r.next_hop().as_ref()).is_some_and(|a| changed.contains(a)))
            .map(|(nlri, _)| *nlri),
    );
    Some(true)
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

    /// Reads the host's addresses and, if they changed, starts the walk for the
    /// received routes whose next hop became, or is no longer, one of them.
    /// [`step_fib_recompute`](Self::step_fib_recompute) does it, a step at a
    /// time.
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
        #[cfg(test)]
        if self.own_addresses.walk.is_some()
            && super::mutants::active(super::mutants::Mutant::OwnAddressWalkNotRestarted)
        {
            return;
        }
        let unfinished = self.own_addresses.walk.take();
        #[cfg(test)]
        let unfinished = unfinished.filter(|_| {
            !super::mutants::active(super::mutants::Mutant::OwnAddressWalkForgetsFirstChange)
        });
        let mut changed = unfinished.map(|w| w.changed).unwrap_or_default();
        changed.add_difference(&before, &self.own_addresses.current);
        let mut peers: Vec<IpAddr> = self.adj_ribs_in.keys().copied().collect();
        peers.sort_unstable();
        self.own_addresses.walk = Some(Walk::new(changed, peers));
    }

    /// One hold's part of the walk: reads and imports at most
    /// [`FIB_RECOMPUTE_PREFIXES`] routes, for [`FIB_RECOMPUTE_TIME`] from
    /// `started`, and sends what changed.
    pub(super) fn step_own_address_import(&mut self, started: Instant) {
        let Some(mut walk) = self.own_addresses.walk.take() else {
            return;
        };
        #[cfg(test)]
        let (unbounded_reads, unbounded_imports) = (
            super::mutants::active(super::mutants::Mutant::OwnAddressScanInOneHold),
            super::mutants::active(super::mutants::Mutant::OwnAddressImportInOneHold),
        );
        #[cfg(not(test))]
        let (unbounded_reads, unbounded_imports) = (false, false);
        let mut budget = Budget {
            started,
            done: 0,
            unbounded_reads: unbounded_reads || unbounded_imports,
            unbounded_imports,
        };
        let (mut effects, mut nlris) = (RibEffects::default(), Vec::new());
        let (mut effects_v6, mut nlris_v6) = (RibEffects::default(), Vec::new());
        // Routes import policy changes alike share a record within the step.
        let mut records = RecordSet::new();

        let finished = loop {
            let Some(&peer) = walk.peers.last() else {
                break true;
            };
            if !walk.found_v4.is_empty() || !walk.found_v6.is_empty() {
                if !budget.import() {
                    break false;
                }
                walk.imported += 1;
                if let Some(nlri) = walk.found_v4.pop() {
                    if let Some(effect) = self.import_again_v4(peer, &nlri, &mut records) {
                        effects.push(effect);
                        nlris.push(nlri);
                    }
                } else if let Some(nlri) = walk.found_v6.pop()
                    && let Some(effect) = self.import_again_v6(peer, &nlri, &mut records)
                {
                    effects_v6.push(effect);
                    nlris_v6.push(nlri);
                }
                continue;
            }
            let (part, changed) = (walk.part, &walk.changed);
            let read = if walk.v6 {
                let table = self.adj_ribs_in_v6.get(&peer);
                read_part(table, part, changed, &mut budget, &mut walk.found_v6)
            } else {
                let table = self.adj_ribs_in.get(&peer);
                read_part(table, part, changed, &mut budget, &mut walk.found_v4)
            };
            match read {
                Some(true) => walk.part += 1,
                Some(false) => break false,
                None => walk.next_table(),
            }
        };

        if !nlris.is_empty() {
            self.program_fib_v4(effects);
            self.propagate_to_all_peers(&nlris);
            self.emit_route_events(&nlris);
        }
        if !nlris_v6.is_empty() {
            self.program_fib_v6(effects_v6);
            self.propagate_to_all_peers_v6(&nlris_v6);
            self.emit_route_events_v6(&nlris_v6);
        }
        if !finished {
            self.own_addresses.walk = Some(walk);
        } else if walk.imported > 0 {
            tracing::warn!(
                routes = walk.imported,
                "this host's addresses changed: received routes whose NEXT_HOP became, or is \
                 no longer, one of them were judged again (RFC 4271 §6.3 (a))"
            );
        }
    }

    /// Judges `peer`'s route for `nlri` as its arrival now would. `None` if
    /// there is none, or its prefix's selection is still deferred (RFC 4724
    /// §4.1, ADR-089), which then judges it itself.
    fn import_again_v4(
        &mut self,
        peer: IpAddr,
        nlri: &Nlri<Ipv4Addr>,
        records: &mut RecordSet,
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
        let decision = pipeline.classify_gated(&self.ingress_gate(peer), raw, records);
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
        records: &mut RecordSet,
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
        let decision = pipeline.classify_gated(&self.ingress_gate(peer), raw, records);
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
