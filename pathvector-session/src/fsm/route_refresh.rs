//! A ROUTE-REFRESH received in Established (RFC 2918, RFC 7313).
//!
//! The FSM decides only whether the message is a request it must act on; the
//! re-advertisement itself is the caller's, which owns the Adj-RIB-Out.
//!
//! RFC 2918 §4: "If a BGP speaker receives from its peer a ROUTE-REFRESH
//! message with the <AFI, SAFI> that the speaker didn't advertise to the peer
//! at the session establishment time via capability advertisement, the speaker
//! shall ignore such a message. Otherwise, the BGP speaker shall re-advertise
//! to that peer the Adj-RIB-Out of the <AFI, SAFI> carried in the message,
//! based on its outbound route filtering policy."
//!
//! RFC 7313 §3.2 updates RFC 2918 by redefining its Reserved octet as the
//! Message Subtype: "0 - Normal route refresh request", "1 - Demarcation of the
//! beginning of a route refresh (`BoRR`) operation", "2 - Demarcation of the
//! ending of a route refresh (`EoRR`) operation". Only subtype 0 is a request.
//! The Enhanced Route Refresh Capability (code 70) is not advertised, so a
//! conforming peer never sends `BoRR` or `EoRR` to us (RFC 7313 §4: those
//! procedures "are applicable only if a BGP speaker has received the 'Enhanced
//! Route Refresh Capability' from a peer"). If one arrives anyway it is not a
//! request and there is no stale-route procedure to run, so it is ignored and
//! logged. Any other subtype is ignored as RFC 7313 §5 requires: "When the BGP
//! speaker receives a ROUTE-REFRESH message with a 'Message Subtype' field other
//! than 0, 1, or 2, it MUST ignore the received ROUTE-REFRESH message. It SHOULD
//! log an error for further analysis."

use pathvector_types::AfiSafi;

use super::{Fsm, FsmOutput};
use crate::message::{Capability, RouteRefreshMessage, RouteRefreshSubtype};

impl Fsm {
    /// Handles a ROUTE-REFRESH in Established from a peer we advertised the
    /// Route Refresh Capability to. Never changes state or timers: RFC 4271
    /// restarts the `HoldTimer` only for KEEPALIVE and UPDATE.
    pub(super) fn on_route_refresh(&self, request: &RouteRefreshMessage) -> Vec<FsmOutput> {
        let afi_safi = request.afi_safi;
        match request.subtype {
            RouteRefreshSubtype::Refresh if self.advertised_family(afi_safi) => {
                vec![FsmOutput::RouteRefreshRequested(afi_safi)]
            }
            RouteRefreshSubtype::Refresh => {
                tracing::debug!(
                    %afi_safi,
                    "ignoring ROUTE-REFRESH for an address family not advertised to the peer \
                     (RFC 2918 §4)"
                );
                vec![]
            }
            RouteRefreshSubtype::BeginRefresh | RouteRefreshSubtype::EndRefresh => {
                tracing::warn!(
                    %afi_safi,
                    subtype = ?request.subtype,
                    "ignoring ROUTE-REFRESH BoRR/EoRR: Enhanced Route Refresh was not \
                     advertised to the peer (RFC 7313 §4)"
                );
                vec![]
            }
            RouteRefreshSubtype::Unknown(subtype) => {
                tracing::error!(
                    %afi_safi,
                    subtype,
                    "ignoring ROUTE-REFRESH with an unknown message subtype (RFC 7313 §5)"
                );
                vec![]
            }
        }
    }

    /// Whether our OPEN on this connection advertised `afi_safi`.
    ///
    /// A Multiprotocol Extensions capability (RFC 4760 §8) names it; an OPEN
    /// with none carries IPv4 unicast only, the family of base BGP-4
    /// (RFC 4271).
    fn advertised_family(&self, afi_safi: AfiSafi) -> bool {
        let mut families = self
            .config
            .capabilities
            .iter()
            .filter_map(|c| match c {
                Capability::MultiProtocol(f) => Some(*f),
                _ => None,
            })
            .peekable();
        if families.peek().is_none() {
            return afi_safi == AfiSafi::IPV4_UNICAST;
        }
        families.any(|f| f == afi_safi)
    }
}
