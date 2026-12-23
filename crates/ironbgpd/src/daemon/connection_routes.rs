// daemon/connection_routes.rs — RFC 4271 §8.2.2 "deletes all routes
// associated with this connection": at `Terminated`, and with the Cease of an
// exceeded maximum-prefix limit.
#[allow(clippy::wildcard_imports)]
use super::*;
use ironbgp_types::IpAddress;
use std::collections::hash_map::Entry;

/// Reduces `changes`, all made to the tables but none yet programmed into the
/// FIB, to what the FIB must still be told. `loc_rib` is the table they ended
/// in.
///
/// - A prefix whose best path changed gets one change, to what `loc_rib` now
///   holds, so a route that came and went in between is never installed.
/// - A null route is reported only if the prefix ends up on the other side of
///   blackholed from where it started. One claimed and released in between was
///   never in the kernel, and the `Withdraw` for it must not be sent: the FIB
///   port keeps one pending call per prefix, so it would replace the unicast
///   withdrawal the prefix still needs.
///
/// Pure, and O(n) in the number of changes.
fn net_effects<A: IpAddress>(changes: RibEffects<A>, loc_rib: &LocRib<A>) -> RibEffects<A> {
    let mut seen = HashSet::new();
    let best = changed_nlris(&changes.best)
        .into_iter()
        .filter(|nlri| seen.insert(*nlri))
        .map(|nlri| match loc_rib.best(&nlri) {
            Some(route) => BestPathChange::Announced(nlri, route.to_route()),
            None => BestPathChange::Withdrawn(nlri),
        })
        .collect();

    // Per prefix, its first and last transition. The book reports only real
    // ones, so they alternate: the two are equal exactly when the prefix ended
    // up changed.
    let mut positions = HashMap::new();
    let mut transitions: Vec<(BlackholeChange<A>, BlackholeChange<A>)> = Vec::new();
    for change in changes.blackhole {
        let (BlackholeChange::Install(nlri) | BlackholeChange::Withdraw(nlri)) = change;
        match positions.entry(nlri) {
            Entry::Vacant(entry) => {
                entry.insert(transitions.len());
                transitions.push((change, change));
            }
            Entry::Occupied(entry) => transitions[*entry.get()].1 = change,
        }
    }
    let blackhole = transitions
        .into_iter()
        .filter_map(|(first, last)| (first == last).then_some(last))
        .collect();

    RibEffects { best, blackhole }
}

/// `first` followed by `then`.
fn followed_by<A: IpAddress>(mut first: RibEffects<A>, then: RibEffects<A>) -> RibEffects<A> {
    first.best.extend(then.best);
    first.blackhole.extend(then.blackhole);
    first
}

impl DaemonState {
    /// Deletes every route of `peer_ip`'s connection, in both families, from
    /// its Adj-RIBs-In, the Loc-RIBs and the blackhole books, and returns what
    /// that changed.
    ///
    /// Programming the FIB and telling other peers are the caller's job.
    pub(super) fn delete_connection_routes(
        &mut self,
        peer_ip: IpAddr,
    ) -> (RibEffects<Ipv4Addr>, RibEffects<Ipv6Addr>) {
        let peer_id = PeerId::from(peer_ip);
        // The Loc-RIB is looked at only where the peer's routes are: its
        // Adj-RIB-In names them, so a connection that sent nothing costs
        // nothing, whatever the size of the table (#107, ADR-071).
        let mut likely_v4 = Vec::new();
        if let Some(adj_rib_in) = self.adj_ribs_in.get_mut(&peer_ip) {
            likely_v4.extend(adj_rib_in.routes().map(|(nlri, _)| *nlri));
            super::peering::retire_off_lock(adj_rib_in.clear());
        }
        let mut likely_v6 = Vec::new();
        if let Some(adj_rib_in) = self.adj_ribs_in_v6.get_mut(&peer_ip) {
            likely_v6.extend(adj_rib_in.routes().map(|(nlri, _)| *nlri));
            super::peering::retire_off_lock(adj_rib_in.clear());
        }
        // Counted toward the interner's next sweep, which runs after a later
        // UPDATE: these routes are dropped off the lock, so a sweep now could
        // still find them in use.
        self.received_attrs
            .released(likely_v4.len() + likely_v6.len());
        // The blackhole claims too: RFC 7999 null routes bypass the Loc-RIB,
        // so `rib_withdraw_peer_*` never reports them.
        let v4 = RibEffects {
            best: self.rib_withdraw_peer_from_v4(&peer_id, likely_v4),
            blackhole: self.blackholes.v4.release_peer(peer_id),
        };
        let v6 = RibEffects {
            best: self.rib_withdraw_peer_from_v6(&peer_id, likely_v6),
            blackhole: self.blackholes.v6.release_peer(peer_id),
        };
        // Nothing is left to be stale.
        self.gr.stop_stale_timer_v4(peer_ip);
        self.gr.stop_stale_timer_v6(peer_ip);
        (v4, v6)
    }

    /// Deletes the routes of a connection whose last UPDATE took it over its
    /// maximum-prefix limit, as the Cease is decided (RFC 4271 §8.2.2,
    /// `AutomaticStop`).
    ///
    /// `update_v4` and `update_v6` are what that UPDATE changed in the tables.
    /// None of it has been programmed or propagated, and its withdrawals and
    /// replacements are no longer visible in the tables, so it is reconciled
    /// here with the deletion. What the UPDATE announced is deleted with the
    /// rest: the FIB and the other peers never get it.
    ///
    /// The other peers are told at once, as for any other lost session; the
    /// closing session itself is sent nothing.
    pub(super) fn delete_over_limit_connection(
        &mut self,
        peer_ip: IpAddr,
        update_v4: RibEffects<Ipv4Addr>,
        update_v6: RibEffects<Ipv6Addr>,
    ) {
        let (deleted_v4, deleted_v6) = self.delete_connection_routes(peer_ip);
        let v4 = net_effects(followed_by(update_v4, deleted_v4), &self.rib.loc_rib);
        let v6 = net_effects(followed_by(update_v6, deleted_v6), &self.rib.loc_rib_v6);
        let changed_v4 = changed_nlris(&v4.best);
        let changed_v6 = changed_nlris(&v6.best);

        self.program_fib_v4(v4);
        self.program_fib_v6(v6);
        self.sync_received(peer_ip);
        self.repropagate_peer_prefixes_v4(peer_ip, &changed_v4);
        self.repropagate_peer_prefixes_v6(peer_ip, &changed_v6);
        self.emit_route_events(&changed_v4);
        self.emit_route_events_v6(&changed_v6);
        let _ = self.peer_tx.send(proto::PeerEvent {
            r#type: proto::PeerEventType::Changed as i32,
            peer: None,
            daemon_instance_id: String::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironbgp_rib::oracle::AlwaysReachable;
    use ironbgp_types::{AsPath, NextHop, Origin};

    fn nlri(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    fn route(s: &str) -> Route<Ipv4Addr> {
        ironbgp_rib::RouteBuilder::new(nlri(s), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
            .build()
    }

    fn net(
        best: Vec<BestPathChange<Ipv4Addr>>,
        blackhole: Vec<BlackholeChange<Ipv4Addr>>,
        loc_rib: &LocRib<Ipv4Addr>,
    ) -> RibEffects<Ipv4Addr> {
        net_effects(RibEffects { best, blackhole }, loc_rib)
    }

    #[test]
    fn best_changes_collapse_to_what_the_loc_rib_ended_with() {
        let (kept, gone) = ("10.0.0.0/8", "192.0.2.0/24");
        let mut loc_rib = LocRib::new();
        let peer = PeerId::from(Ipv4Addr::new(10, 0, 0, 2));
        loc_rib.insert(peer, route(kept), &AlwaysReachable);

        let net = net(
            vec![
                BestPathChange::Announced(nlri(gone), route(gone)),
                BestPathChange::Withdrawn(nlri(kept)),
                BestPathChange::Unchanged,
                BestPathChange::Withdrawn(nlri(gone)),
                BestPathChange::Announced(nlri(kept), route(kept)),
            ],
            vec![],
            &loc_rib,
        );

        let held = loc_rib.best(&nlri(kept)).unwrap().to_route();
        assert_eq!(
            net.best,
            vec![
                BestPathChange::Withdrawn(nlri(gone)),
                BestPathChange::Announced(nlri(kept), held),
            ]
        );
    }

    #[test]
    fn only_a_null_route_that_ends_up_changed_is_reported() {
        use BlackholeChange::{Install, Withdraw};
        let [came, went, came_and_went, went_and_came] = [
            "192.0.2.1/32",
            "192.0.2.2/32",
            "192.0.2.3/32",
            "192.0.2.4/32",
        ]
        .map(nlri);

        let net = net(
            vec![],
            vec![
                Install(came),
                Withdraw(went),
                Install(came_and_went),
                Withdraw(went_and_came),
                Withdraw(came_and_went),
                Install(went_and_came),
                // Gone, back and gone again.
                Install(went),
                Withdraw(went),
            ],
            &LocRib::new(),
        );

        assert_eq!(net.blackhole, vec![Install(came), Withdraw(went)]);
        assert!(net.best.is_empty());
    }
}
