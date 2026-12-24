// daemon/route_refresh.rs — answering a peer's ROUTE-REFRESH (RFC 2918).
use super::outbound_queue::WalkMode;
#[allow(clippy::wildcard_imports)]
use super::*;

impl DaemonState {
    /// Re-advertises `peer_ip`'s Adj-RIB-Out for `afi_safi`.
    ///
    /// RFC 2918 §4: "the BGP speaker shall re-advertise to that peer the
    /// Adj-RIB-Out of the <AFI, SAFI> carried in the message, based on its
    /// outbound route filtering policy." The session has already ignored a
    /// request for a family our OPEN did not advertise. Every ROUTE-REFRESH
    /// is a request: its Reserved octet is "ignored by the receiver"
    /// (RFC 2918 §3), as Enhanced Route Refresh (RFC 7313) is not supported.
    ///
    /// A refresh walk over the family's table (#281, see `outbound_queue`):
    /// each route is re-evaluated under the peer's current export policy as
    /// the walk reaches it, and what the Adj-RIB-Out then holds is sent again,
    /// or withdrawn if the peer held it and no longer may; a prefix already
    /// pending stays where it is, and may go twice: once as the change it is,
    /// once for the walk (accepted, #595: ADR-022, amendment of 2026-12-24). A
    /// request while another pass is under way
    /// (the initial walk, say) is a follow-up full pass once it ends, never
    /// the rest of the current one: so a request during the initial update
    /// re-advertises what it already sent too, not only the rest. No
    /// End-of-RIB follows, because none is required: RFC 2918
    /// defines no completion marker, and RFC 4724 §2 defines End-of-RIB for
    /// "the initial routing update" (it does not forbid one later; we just do
    /// not send it). With Enhanced Route Refresh (RFC 7313), which is not
    /// supported, `BoRR` and `EoRR` would bracket this (RFC 7313 §4).
    ///
    /// Families without an Adj-RIB-Out here are not answered: IPv6 unicast
    /// when the peer did not negotiate it (we never send it any), and any
    /// family other than IPv4 or IPv6 unicast (not advertised).
    pub(crate) fn on_route_refresh(&mut self, peer_ip: IpAddr, afi_safi: AfiSafi) {
        if !self.rib.peer_types.contains_key(&peer_ip) {
            tracing::debug!(peer = %peer_ip, %afi_safi, "ROUTE-REFRESH from a peer that is not established — ignoring");
            return;
        }
        if self.closing.is_closing(peer_ip) {
            // Its session is being reset; the new one gets a full dump.
            tracing::debug!(peer = %peer_ip, %afi_safi, "ROUTE-REFRESH from a closing session — ignoring");
            return;
        }
        let marked = match afi_safi {
            AfiSafi::IPV4_UNICAST => {
                // RFC 4724 §4.1 deferral: nothing has been advertised yet,
                // and the gate-open dump sends the whole table.
                if self.selection_deferral.v4_deferred() {
                    return;
                }
                let end = self.rib.loc_rib.last_best_prefix();
                self.walkable_v4(peer_ip)
                    && self
                        .peer_queue(peer_ip)
                        .map(|q| q.v4.request_walk(WalkMode::Refresh, end))
                        .is_some()
                    && begin(self.adj_ribs_out.get_mut(&peer_ip))
            }
            AfiSafi::IPV6_UNICAST => {
                if self.selection_deferral.v6_deferred() {
                    return;
                }
                let end = self.rib.loc_rib_v6.last_best_prefix();
                self.walkable_v6(peer_ip)
                    && self
                        .peer_queue(peer_ip)
                        .map(|q| q.v6.request_walk(WalkMode::Refresh, end))
                        .is_some()
                    && begin(self.adj_ribs_out_v6.get_mut(&peer_ip))
            }
            _ => false,
        };
        if !marked {
            tracing::debug!(
                peer = %peer_ip,
                %afi_safi,
                "ROUTE-REFRESH for a family with no Adj-RIB-Out for this peer — nothing to send"
            );
            return;
        }
        self.pump_peer(peer_ip);
        self.sync_advertised(peer_ip);
        tracing::info!(
            peer = %peer_ip,
            %afi_safi,
            "re-advertising Adj-RIB-Out on ROUTE-REFRESH (RFC 2918 §4)"
        );
    }
}

/// Starts the refresh in the peer's table (`AdjRibOut::begin_refresh`), and
/// says whether it has one.
fn begin<A: ironbgp_types::IpAddress>(adj: Option<&mut AdjRibOut<A>>) -> bool {
    #[cfg(test)]
    if super::mutants::active(super::mutants::Mutant::RefreshLetsChangesSettle) {
        return adj.is_some();
    }
    adj.map(AdjRibOut::begin_refresh).is_some()
}
