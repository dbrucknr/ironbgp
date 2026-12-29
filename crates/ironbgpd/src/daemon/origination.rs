// daemon/origination.rs — Local route origination and withdrawal.
use super::originated_limit::Key;
#[allow(clippy::wildcard_imports)]
use super::*;

/// How soon a batch of changes is to reach the peers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// In its turn, with every other change.
    Ordinary,
    /// One change made by a call of its own: ahead of the later changes already
    /// pending, such as a large batch's (ADR-082).
    Single,
    /// Ahead of ordinary changes: each session sends urgent ones in
    /// [`URGENT_RUN`](super::outbound_queue::URGENT_RUN) of every
    /// `URGENT_RUN + 1` UPDATEs while both are pending.
    Urgent,
}

impl DaemonState {
    /// How many routes of each family are originated now, IPv4 first.
    pub(super) fn originated_count(&self) -> [usize; 2] {
        [
            self.rib.originated_routes.len(),
            self.rib.originated_routes_v6.len(),
        ]
    }

    /// Publishes [`Self::originated_count`], for `/metrics`, and for `/readyz`
    /// and `GetOriginationLimits` (ADR-093, ADR-099).
    fn publish_originated_routes(&self) {
        let [v4, v6] = self.originated_count();
        crate::metrics::update_originated_routes(v4, v6);
        self.originated_limit.set_originated(v4, v6);
    }

    /// A single route: what is owed for it goes ahead of the later changes
    /// already pending, such as a large batch's (ADR-082).
    pub(crate) fn originate_route(&mut self, route: Route<Ipv4Addr>) {
        self.originate_routes_as(Class::Single, vec![route]);
    }

    /// [`originate_routes_as`](Self::originate_routes_as), as an ordinary batch.
    #[cfg(test)]
    pub(crate) fn originate_routes(&mut self, routes: Vec<Route<Ipv4Addr>>) {
        self.originate_routes_as(Class::Ordinary, routes);
    }

    /// Injects a batch of routes into the Loc-RIB and advertises all of them
    /// to established peers in a single propagation pass.
    ///
    /// All routes are inserted before propagation begins — one `propagate_to_all_peers`
    /// call regardless of batch size. This matches GoBGP `AddPathStream` semantics.
    ///
    /// Originated routes bypass import policy; they go directly into Loc-RIB.
    /// Export policy still applies on the outbound side.
    ///
    /// Routes with equal attributes share one stored record through
    /// `originated_records` (ADR-113), and records with equal rare attributes
    /// one allocation of those through `originated_attrs` (ADR-025); every
    /// origination, of either family and from any caller, passes through here
    /// or `originate_routes_v6_as`.
    pub(crate) fn originate_routes_as(&mut self, class: Class, routes: Vec<Route<Ipv4Addr>>) {
        let changed = self.originate_routes_unsent(class, routes);
        self.flush_as(class, &changed, &[]);
    }

    /// [`originate_routes_as`](Self::originate_routes_as), but for sending it: what the peers are owed
    /// stays buffered, until [`flush_within`](Self::flush_within) in the same
    /// hold. Returns the prefixes.
    pub(crate) fn originate_routes_unsent(
        &mut self,
        class: Class,
        routes: Vec<Route<Ipv4Addr>>,
    ) -> Vec<Nlri<Ipv4Addr>> {
        self.route_activity.originated(false, routes.len());
        let mut nlris = Vec::with_capacity(routes.len());
        let mut fib_changes = Vec::new();
        for mut route in routes {
            // Bits beyond the prefix length are irrelevant (RFC 4271 §4.3):
            // track, report and advertise the one canonical spelling, which
            // is also what the RIB stores.
            route.nlri = route.nlri.masked();
            let nlri = route.nlri;
            self.note_asked_v4(nlri);
            self.rib_mut().originated_routes.insert(nlri);
            let fib_change = self.store_originated_v4(route);
            if self.fib_manager.is_some() && !origination_skips_fib() {
                fib_changes.push(fib_change);
            }
            nlris.push(nlri);
        }
        // The kernel route the daemon added for a learned route that one of
        // these displaced is removed (local policy, ADR-109).
        self.program_fib_v4(RibEffects::from_best(fib_changes));
        // WatchRoutes streams Loc-RIB best routes: report each prefix as
        // the table now has it, which is not this route when a learned one
        // wins best-path (issue #120).
        self.emit_route_events(&nlris);
        self.propagate_to_all_peers(&nlris);
        if class == Class::Urgent {
            for &nlri in &nlris {
                self.recent_urgent.add(nlri);
            }
        }
        self.originated_attrs.maybe_sweep();
        self.publish_originated_routes();
        nlris
    }

    /// Sends what the changes just made to `nlris` and `nlris_v6` buffered.
    ///
    /// Single and urgent ones are given their place before anything is pumped, or
    /// older changes would take the room there is (#834), and in the hold that
    /// made them: a batch is applied over several holds, and may be
    /// cancelled between two, so its end is too late.
    fn flush_as(&mut self, class: Class, nlris: &[Nlri<Ipv4Addr>], nlris_v6: &[Nlri<Ipv6Addr>]) {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::UrgentAfterThePump) {
            self.flush_pending();
        }
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::SingleAheadAfterThePump) {
            self.flush_pending();
        }
        let mut budget = HoldBudget::new(self.hold_limits);
        self.flush_within(class, nlris, nlris_v6, &mut budget);
    }

    /// Sends what the changes to `nlris` and `nlris_v6`, just made as `class`,
    /// left buffered, on what is left of the hold's `budget`. Once for all the
    /// changes of a hold: an UPDATE then carries as many of them as fit, not
    /// only those of one run (#834).
    pub(crate) fn flush_within(
        &mut self,
        class: Class,
        nlris: &[Nlri<Ipv4Addr>],
        nlris_v6: &[Nlri<Ipv6Addr>],
        budget: &mut HoldBudget,
    ) {
        match class {
            Class::Ordinary => {}
            Class::Single => self.send_single(nlris, nlris_v6, budget),
            Class::Urgent => self.send_urgent(nlris, nlris_v6, budget),
        }
        self.flush_pending_within(budget);
    }

    /// The record for one more originated route with `attrs`.
    fn originated_record(&mut self, attrs: RouteAttrs) -> AttrRecord {
        if not_interned() {
            return AttrRecord::new(attrs);
        }
        let Self {
            originated_records,
            originated_attrs,
            ..
        } = self;
        let (record, held) = originated_records.intern(attrs, |mut attrs| {
            attrs.rare = originated_attrs.intern(attrs.rare.take());
            attrs
        });
        if held {
            // Not seen by the interner, but it may replace a route with
            // another set.
            originated_attrs.released(1);
        }
        record
    }

    /// One originated route no longer uses `record`.
    fn release_originated(&mut self, record: Option<&AttrRecord>) {
        if let Some(record) = record
            && !not_interned()
        {
            self.originated_records.release(record);
        }
    }

    /// Makes `route` the local-origin candidate for its prefix, with the
    /// record of the originated routes equal to it. The route it replaces
    /// gives up its record after, so an equal one is kept.
    fn store_originated_v4(&mut self, route: Route<Ipv4Addr>) -> BestPathChange<Ipv4Addr> {
        let route = SharedRoute::new(route.nlri, self.originated_record(route.attrs));
        let oracle = Arc::clone(&self.oracle_v4);
        let (change, replaced) = self.rib_mut().loc_rib.insert_replacing(
            PeerId::from(LOCAL_ORIGIN_PEER),
            route,
            &*oracle,
        );
        self.release_originated(replaced.as_ref());
        change
    }

    /// Removes the local-origin candidate for `nlri`, if there is one.
    fn remove_originated_v4(&mut self, nlri: &Nlri<Ipv4Addr>) -> BestPathChange<Ipv4Addr> {
        self.recent_urgent.remove(nlri);
        let oracle = Arc::clone(&self.oracle_v4);
        let (change, removed) = self.rib_mut().loc_rib.withdraw_removing(
            &PeerId::from(LOCAL_ORIGIN_PEER),
            nlri,
            &*oracle,
        );
        self.release_originated(removed.as_ref());
        change
    }

    /// Makes `route` the local-origin candidate for its prefix, with the
    /// record of the originated routes equal to it. The route it replaces
    /// gives up its record after, so an equal one is kept.
    fn store_originated_v6(&mut self, route: Route<Ipv6Addr>) -> BestPathChange<Ipv6Addr> {
        let route = SharedRoute::new(route.nlri, self.originated_record(route.attrs));
        let oracle = Arc::clone(&self.oracle_v6);
        let (change, replaced) = self.rib_mut().loc_rib_v6.insert_replacing(
            PeerId::from(LOCAL_ORIGIN_PEER),
            route,
            &*oracle,
        );
        self.release_originated(replaced.as_ref());
        change
    }

    /// Removes the local-origin candidate for `nlri`, if there is one.
    fn remove_originated_v6(&mut self, nlri: &Nlri<Ipv6Addr>) -> BestPathChange<Ipv6Addr> {
        self.recent_urgent_v6.remove(nlri);
        let oracle = Arc::clone(&self.oracle_v6);
        let (change, removed) = self.rib_mut().loc_rib_v6.withdraw_removing(
            &PeerId::from(LOCAL_ORIGIN_PEER),
            nlri,
            &*oracle,
        );
        self.release_originated(removed.as_ref());
        change
    }

    /// Injects a single IPv6 route into `loc_rib_v6` and propagates it.
    /// Ahead of the later changes already pending, as `originate_route`.
    pub(crate) fn originate_route_v6(&mut self, route: Route<Ipv6Addr>) {
        self.originate_routes_v6_as(Class::Single, vec![route]);
    }

    /// [`originate_routes_v6_as`](Self::originate_routes_v6_as), as an ordinary batch.
    #[cfg(test)]
    pub(crate) fn originate_routes_v6(&mut self, routes: Vec<Route<Ipv6Addr>>) {
        self.originate_routes_v6_as(Class::Ordinary, routes);
    }

    /// Injects a batch of IPv6 routes into `loc_rib_v6` and propagates all of
    /// them in a single pass (one `propagate_to_all_peers_v6` call).
    pub(crate) fn originate_routes_v6_as(&mut self, class: Class, routes: Vec<Route<Ipv6Addr>>) {
        let changed = self.originate_routes_v6_unsent(class, routes);
        self.flush_as(class, &[], &changed);
    }

    /// [`originate_routes_v6_as`](Self::originate_routes_v6_as), but for sending it: what the peers are owed
    /// stays buffered, until [`flush_within`](Self::flush_within) in the same
    /// hold. Returns the prefixes.
    pub(crate) fn originate_routes_v6_unsent(
        &mut self,
        class: Class,
        routes: Vec<Route<Ipv6Addr>>,
    ) -> Vec<Nlri<Ipv6Addr>> {
        self.route_activity.originated(true, routes.len());
        let mut nlris = Vec::with_capacity(routes.len());
        for mut route in routes {
            route.nlri = route.nlri.masked();
            let nlri = route.nlri;
            self.note_asked_v6(nlri);
            self.rib_mut().originated_routes_v6.insert(nlri);
            let fib_change = self.store_originated_v6(route);
            self.program_fib_v6(RibEffects::from_best(vec![fib_change]));
            nlris.push(nlri);
        }
        // WatchRoutes streams Loc-RIB best routes: report each prefix as
        // the table now has it, which is not this route when a learned one
        // wins best-path (issue #120).
        self.emit_route_events_v6(&nlris);
        self.propagate_to_all_peers_v6(&nlris);
        if class == Class::Urgent {
            for &nlri in &nlris {
                self.recent_urgent_v6.add(nlri);
            }
        }
        self.originated_attrs.maybe_sweep();
        self.publish_originated_routes();
        nlris
    }

    /// Withdraws a single locally originated route.
    ///
    /// No-op if the prefix was not previously originated.
    /// Ahead of the later changes already pending, as `originate_route`.
    pub(crate) fn withdraw_originated_route(&mut self, nlri: Nlri<Ipv4Addr>) {
        self.withdraw_originated_routes_as(Class::Single, &[nlri]);
    }

    /// [`withdraw_originated_routes_as`](Self::withdraw_originated_routes_as), as an ordinary batch.
    #[cfg(test)]
    pub(crate) fn withdraw_originated_routes(&mut self, nlris: &[Nlri<Ipv4Addr>]) {
        self.withdraw_originated_routes_as(Class::Ordinary, nlris);
    }

    /// Withdraws a batch of locally originated routes in a single propagation
    /// pass.
    pub(crate) fn withdraw_originated_routes_as(&mut self, class: Class, nlris: &[Nlri<Ipv4Addr>]) {
        let changed = self.withdraw_originated_routes_unsent(class, nlris);
        self.flush_as(class, &changed, &[]);
    }

    /// [`withdraw_originated_routes_as`](Self::withdraw_originated_routes_as), but for sending it: what the peers are owed
    /// stays buffered, until [`flush_within`](Self::flush_within) in the same
    /// hold. Returns the prefixes.
    pub(crate) fn withdraw_originated_routes_unsent(
        &mut self,
        class: Class,
        nlris: &[Nlri<Ipv4Addr>],
    ) -> Vec<Nlri<Ipv4Addr>> {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::Ipv4OriginatedWithdrawalIgnored) {
            return Vec::new();
        }
        let nlris: Vec<_> = nlris.iter().map(|n| n.masked()).collect();
        self.originated_attrs.released(nlris.len());
        let mut withdrawn = Vec::with_capacity(nlris.len());
        for nlri in &nlris {
            if self.rib_mut().originated_routes.remove(nlri) {
                withdrawn.push(*nlri);
            }
            self.displacements.v4.clear(nlri);
            let fib_change = self.remove_originated_v4(nlri);
            self.program_fib_v4(RibEffects::from_best(vec![fib_change]));
        }
        self.route_activity.withdrawn(false, withdrawn.len());
        self.originated_limit.withdrawn(
            withdrawn.iter().map(|n| Key::v4(*n)),
            self.originated_count(),
        );
        // As in `originate_routes`: the prefix as the table now has it,
        // so a learned route that was best stays (issue #120). A prefix that
        // was not originated is a no-op and reports nothing.
        self.emit_route_events(&withdrawn);
        self.propagate_to_all_peers(&nlris);
        if class == Class::Urgent && !withdrawn_not_remembered() {
            for &nlri in &nlris {
                self.recent_withdrawn.add(nlri);
            }
        }
        self.originated_attrs.maybe_sweep();
        self.publish_originated_routes();
        nlris
    }

    /// Withdraws a single locally originated IPv6 route.
    ///
    /// No-op if the prefix was not previously originated.
    /// Ahead of the later changes already pending, as `originate_route`.
    pub(crate) fn withdraw_originated_route_v6(&mut self, nlri: Nlri<Ipv6Addr>) {
        self.withdraw_originated_routes_v6_as(Class::Single, &[nlri]);
    }

    /// [`withdraw_originated_routes_v6_as`](Self::withdraw_originated_routes_v6_as), as an ordinary batch.
    #[cfg(test)]
    pub(crate) fn withdraw_originated_routes_v6(&mut self, nlris: &[Nlri<Ipv6Addr>]) {
        self.withdraw_originated_routes_v6_as(Class::Ordinary, nlris);
    }

    /// Withdraws a batch of locally originated IPv6 routes in a single
    /// propagation pass.
    pub(crate) fn withdraw_originated_routes_v6_as(
        &mut self,
        class: Class,
        nlris: &[Nlri<Ipv6Addr>],
    ) {
        let changed = self.withdraw_originated_routes_v6_unsent(class, nlris);
        self.flush_as(class, &[], &changed);
    }

    /// [`withdraw_originated_routes_v6_as`](Self::withdraw_originated_routes_v6_as), but for sending it: what the peers are owed
    /// stays buffered, until [`flush_within`](Self::flush_within) in the same
    /// hold. Returns the prefixes.
    pub(crate) fn withdraw_originated_routes_v6_unsent(
        &mut self,
        class: Class,
        nlris: &[Nlri<Ipv6Addr>],
    ) -> Vec<Nlri<Ipv6Addr>> {
        let nlris: Vec<_> = nlris.iter().map(|n| n.masked()).collect();
        self.originated_attrs.released(nlris.len());
        let mut withdrawn = Vec::with_capacity(nlris.len());
        for nlri in &nlris {
            if self.rib_mut().originated_routes_v6.remove(nlri) {
                withdrawn.push(*nlri);
            }
            self.displacements.v6.clear(nlri);
            let fib_change = self.remove_originated_v6(nlri);
            self.program_fib_v6(RibEffects::from_best(vec![fib_change]));
        }
        // As in `originate_routes_v6`: the prefix as the table now has it,
        // so a learned route that was best stays (issue #120). A prefix that
        // was not originated is a no-op and reports nothing.
        self.route_activity.withdrawn(true, withdrawn.len());
        self.originated_limit.withdrawn(
            withdrawn.iter().map(|n| Key::v6(*n)),
            self.originated_count(),
        );
        self.emit_route_events_v6(&withdrawn);
        self.propagate_to_all_peers_v6(&nlris);
        if class == Class::Urgent && !withdrawn_not_remembered() {
            for &nlri in &nlris {
                self.recent_withdrawn_v6.add(nlri);
            }
        }
        self.originated_attrs.maybe_sweep();
        self.publish_originated_routes();
        nlris
    }
}

/// `Mutant::WithdrawnNotRemembered` (test builds only).
fn withdrawn_not_remembered() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::WithdrawnNotRemembered);
    #[cfg(not(test))]
    false
}

/// `Mutant::OriginationNotInterned` (test builds only): each origination
/// keeps a record and a rare-attribute set of its own.
fn not_interned() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::OriginationNotInterned);
    #[cfg(not(test))]
    false
}

/// `Mutant::Ipv4OriginationSkipsFib` (test builds only): what an IPv4
/// origination displaces is not reported to the FIB, as before #323.
fn origination_skips_fib() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::Ipv4OriginationSkipsFib);
    #[cfg(not(test))]
    false
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use ironbgp_rib::BestPathChange;
    use ironbgp_types::{AsPath, NextHop, Nlri, Origin};
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;
    use crate::daemon::tests::{make_state, with_recording_fib};

    const LOCAL_AS: u32 = 65001;
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
    const PEER_AS: u32 = 65002;

    /// `(metric_name, sorted_labels) -> DebugValue`, as returned by `capture`.
    type MetricsSnapshot = std::collections::HashMap<(String, Vec<(String, String)>), DebugValue>;

    /// Runs `f` against a fresh, isolated recorder and returns every emitted
    /// metric as `(metric_name, sorted_labels) -> DebugValue`. Duplicated from
    /// `metrics.rs`'s private `capture()` — `metrics-util` is already a
    /// workspace dev-dependency, and this is simpler than exporting a private
    /// test helper across module boundaries.
    fn capture(f: impl FnOnce()) -> MetricsSnapshot {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, f);
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(composite_key, _unit, _desc, value)| {
                let key = composite_key.key();
                let mut labels: Vec<(String, String)> = key
                    .labels()
                    .map(|l| (l.key().to_string(), l.value().to_string()))
                    .collect();
                labels.sort();
                ((key.name().to_string(), labels), value)
            })
            .collect()
    }

    fn route_v6(prefix: &str) -> Route<Ipv6Addr> {
        let nlri: Nlri<Ipv6Addr> = prefix.parse().unwrap();
        RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6("2001:db8::1".parse().unwrap()))
            .build()
    }

    fn route_v4(prefix: &str) -> Route<Ipv4Addr> {
        let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
        RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4("192.0.2.1".parse().unwrap()))
            .build()
    }

    /// `originate_routes_v6` must notify the FIB manager when one is set.
    #[test]
    fn originate_v6_notifies_fib_manager() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        let fib = with_recording_fib(&mut state);

        state.originate_route_v6(route_v6("2001:db8::/32"));

        let changes = fib.v6.lock().unwrap().clone();
        assert!(
            changes
                .iter()
                .any(|c| matches!(c, BestPathChange::Announced(..))),
            "originate_route_v6 must push an Announced FIB change"
        );
    }

    /// `withdraw_originated_routes` must notify the FIB manager for each withdrawn NLRI.
    #[test]
    fn withdraw_v4_notifies_fib_manager() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        let fib = with_recording_fib(&mut state);

        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        state.originate_route(route_v4("10.0.0.0/8"));
        fib.v4.lock().unwrap().clear();

        state.withdraw_originated_route(nlri);

        let changes = fib.v4.lock().unwrap().clone();
        assert!(
            changes
                .iter()
                .any(|c| matches!(c, BestPathChange::Withdrawn(_))),
            "withdraw_originated_route must push a Withdrawn FIB change"
        );
    }

    /// `withdraw_originated_routes_v6` must notify the FIB manager for each withdrawn NLRI.
    #[test]
    fn withdraw_v6_notifies_fib_manager() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        let fib = with_recording_fib(&mut state);

        state.originate_route_v6(route_v6("2001:db8::/32"));
        fib.v6.lock().unwrap().clear();

        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        state.withdraw_originated_route_v6(nlri);

        let changes = fib.v6.lock().unwrap().clone();
        assert!(
            changes
                .iter()
                .any(|c| matches!(c, BestPathChange::Withdrawn(_))),
            "withdraw_originated_route_v6 must push a Withdrawn FIB change"
        );
    }

    fn originated_routes_gauge<'a>(snap: &'a MetricsSnapshot, afi: &str) -> Option<&'a DebugValue> {
        snap.get(&(
            "ironbgpd_bgp_originated_routes".to_string(),
            vec![("afi".to_string(), afi.to_string())],
        ))
    }

    #[test]
    fn originate_routes_updates_originated_routes_gauge() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        let snap = capture(|| {
            state.originate_routes(vec![route_v4("203.0.113.0/24")]);
        });
        assert_eq!(
            originated_routes_gauge(&snap, "ipv4"),
            Some(&DebugValue::Gauge(1.0.into())),
            "originate_routes must update the originated-routes gauge"
        );
        assert_eq!(
            originated_routes_gauge(&snap, "ipv6"),
            Some(&DebugValue::Gauge(0.0.into())),
            "the untouched family must still be (re-)reported, at its real count"
        );
    }

    #[test]
    fn originate_routes_v6_updates_originated_routes_gauge() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        let snap = capture(|| {
            state.originate_routes_v6(vec![route_v6("2001:db8::/32")]);
        });
        assert_eq!(
            originated_routes_gauge(&snap, "ipv6"),
            Some(&DebugValue::Gauge(1.0.into())),
            "originate_routes_v6 must update the originated-routes gauge"
        );
    }

    #[test]
    fn withdraw_originated_routes_updates_gauge_back_to_zero() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        state.originate_route(route_v4("203.0.113.0/24"));

        let nlri: Nlri<Ipv4Addr> = "203.0.113.0/24".parse().unwrap();
        let snap = capture(|| {
            state.withdraw_originated_route(nlri);
        });
        assert_eq!(
            originated_routes_gauge(&snap, "ipv4"),
            Some(&DebugValue::Gauge(0.0.into())),
            "withdraw_originated_routes must update the gauge back to 0"
        );
    }

    #[test]
    fn withdraw_originated_routes_v6_updates_gauge_back_to_zero() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        state.originate_route_v6(route_v6("2001:db8::/32"));

        let nlri: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
        let snap = capture(|| {
            state.withdraw_originated_route_v6(nlri);
        });
        assert_eq!(
            originated_routes_gauge(&snap, "ipv6"),
            Some(&DebugValue::Gauge(0.0.into())),
            "withdraw_originated_routes_v6 must update the gauge back to 0"
        );
    }

    /// Issue #71: two spellings of one destination (RFC 4271 §4.3: trailing
    /// bits are irrelevant) are one originated route — announced to peers with
    /// the canonical prefix, tracked once, and withdrawable by any spelling.
    #[test]
    fn issue_71_originated_host_bit_variants_are_one_route_on_the_wire() {
        let peer = IpAddr::V4(PEER_IP);
        let (mut state, mut rxs) = make_state(LOCAL_AS, &[(peer, PEER_AS)]);
        state.on_established(peer, PEER_IP, PeerType::External, PEER_AS, 90, &[], None);
        let rx = rxs.get_mut(&peer).unwrap();
        while rx.try_recv().is_ok() {}
        let canonical: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();

        state.originate_route(route_v4("10.1.2.3/8"));
        state.originate_route(route_v4("10.200.0.1/8"));

        let mut announced = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            announced.extend(msg.announced);
        }
        assert!(!announced.is_empty());
        assert!(announced.iter().all(|n| *n == canonical), "{announced:?}");
        assert_eq!(state.rib.originated_routes.len(), 1);
        assert_eq!(state.rib.loc_rib.len(), 1);

        state.withdraw_originated_route("10.9.9.9/8".parse().unwrap());

        let mut withdrawn = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            withdrawn.extend(msg.withdrawn);
        }
        assert_eq!(withdrawn, vec![canonical]);
        assert!(state.rib.originated_routes.is_empty());
        assert!(state.rib.loc_rib.is_empty());
    }

    /// The IPv6 half of the above (RFC 4760 §5: "the value of trailing bits is
    /// irrelevant"), observed at the FIB boundary.
    #[test]
    fn issue_71_originated_v6_host_bit_variants_are_one_route() {
        let (mut state, _rxs) = make_state(LOCAL_AS, &[(IpAddr::V4(PEER_IP), PEER_AS)]);
        let fib = with_recording_fib(&mut state);
        let canonical: Nlri<Ipv6Addr> = "2001:db8:8::/45".parse().unwrap();

        state.originate_route_v6(route_v6("2001:db8:9::1/45"));
        state.originate_route_v6(route_v6("2001:db8:f:ffff::/45"));
        assert_eq!(state.rib.originated_routes_v6.len(), 1);
        assert_eq!(state.rib.loc_rib_v6.len(), 1);

        state.withdraw_originated_route_v6("2001:db8:a::/45".parse().unwrap());
        assert!(state.rib.originated_routes_v6.is_empty());
        assert!(state.rib.loc_rib_v6.is_empty());

        let changes = fib.v6.lock().unwrap().clone();
        assert!(changes.iter().all(|c| match c {
            BestPathChange::Announced(n, r) => *n == canonical && r.nlri == canonical,
            BestPathChange::Withdrawn(n) => *n == canonical,
            BestPathChange::Unchanged => true,
        }));
        assert!(
            changes
                .iter()
                .any(|c| matches!(c, BestPathChange::Withdrawn(_)))
        );
    }
}
