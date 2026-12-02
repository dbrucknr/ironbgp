// daemon/route_refresh.rs — answering a peer's ROUTE-REFRESH (RFC 2918).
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
    /// Each route is re-evaluated under the peer's current export policy and
    /// sent through the same coalescing buffer and UPDATE channel as every
    /// other advertisement and the table dump, so a table too large for the
    /// channel stalls the peer exactly as a dump would (#281). No End-of-RIB
    /// follows, because none is required: RFC 2918 defines no completion
    /// marker, and RFC 4724 §2 defines End-of-RIB for "the initial routing
    /// update" (it does not forbid one later; we just do not send it). With
    /// Enhanced Route Refresh (RFC 7313), which is not supported, `BoRR` and
    /// `EoRR` would bracket this.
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
        let sent = match afi_safi {
            AfiSafi::IPV4_UNICAST => {
                // RFC 4724 §4.1 deferral: nothing has been advertised yet,
                // and the gate-open dump sends the whole table.
                if self.selection_deferral.v4_deferred() {
                    return;
                }
                self.table_decisions_v4(peer_ip)
                    .map(|d| self.send_decisions(peer_ip, d))
            }
            AfiSafi::IPV6_UNICAST => {
                if self.selection_deferral.v6_deferred() {
                    return;
                }
                self.table_decisions_v6(peer_ip)
                    .map(|d| self.send_decisions_v6(peer_ip, d))
            }
            _ => None,
        };
        let Some(sent) = sent else {
            tracing::debug!(
                peer = %peer_ip,
                %afi_safi,
                "ROUTE-REFRESH for a family with no Adj-RIB-Out for this peer — nothing to send"
            );
            return;
        };
        self.sync_advertised(peer_ip);
        tracing::info!(
            peer = %peer_ip,
            %afi_safi,
            stalled = !sent,
            "re-advertised Adj-RIB-Out on ROUTE-REFRESH (RFC 2918 §4)"
        );
    }
}
