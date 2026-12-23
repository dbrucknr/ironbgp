//! A ROUTE-REFRESH received in Established (RFC 2918).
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
//! The octet between AFI and SAFI is RFC 2918 §3's "Res. - Reserved (8 bit)
//! field. Should be set to 0 by the sender and ignored by the receiver." It is
//! ignored here: every ROUTE-REFRESH is a request, whatever that octet holds.
//!
//! RFC 7313 §3 redefines the octet as a Message Subtype (0 request, 1 `BoRR`,
//! 2 `EoRR`), but only for a speaker that implements Enhanced Route Refresh:
//! its §4 procedures "are applicable only if a BGP speaker has received the
//! 'Enhanced Route Refresh Capability' from a peer", and its §5 error handling
//! (including "MUST ignore" a subtype other than 0, 1 or 2) likewise "only
//! when a BGP speaker has received" it. This crate does not implement Enhanced
//! Route Refresh, and RFC 5492 §3 has a speaker ignore a capability it does
//! not support, so code 70 in a peer's OPEN changes nothing and the RFC 2918
//! semantics apply in every session. A nonzero octet is logged and otherwise
//! ignored.
//!
//! When Enhanced Route Refresh is implemented, the subtype is to be
//! interpreted only on sessions where it applies per RFC 7313 §4/§5.

use ironbgp_types::AfiSafi;

use super::{Fsm, FsmOutput};
use crate::message::{Capability, RouteRefreshMessage, RouteRefreshSubtype};

impl Fsm {
    /// Handles a ROUTE-REFRESH in Established from a peer we advertised the
    /// Route Refresh Capability to. Never changes state or timers: RFC 4271
    /// restarts the `HoldTimer` only for KEEPALIVE and UPDATE.
    pub(super) fn on_route_refresh(&self, request: &RouteRefreshMessage) -> Vec<FsmOutput> {
        let afi_safi = request.afi_safi;
        if request.subtype != RouteRefreshSubtype::Refresh {
            // RFC 2918 §3: Reserved is "ignored by the receiver".
            tracing::debug!(
                %afi_safi,
                reserved = ?request.subtype,
                "ROUTE-REFRESH with a nonzero Reserved octet; ignoring the octet \
                 (RFC 2918 §3, Enhanced Route Refresh not supported)"
            );
        }
        if self.advertised_family(afi_safi) {
            return vec![FsmOutput::RouteRefreshRequested(afi_safi)];
        }
        tracing::debug!(
            %afi_safi,
            "ignoring ROUTE-REFRESH for an address family not advertised to the peer \
             (RFC 2918 §4)"
        );
        vec![]
    }

    /// Whether our OPEN on this connection advertised `afi_safi`.
    fn advertised_family(&self, afi_safi: AfiSafi) -> bool {
        offers_family(self.local_capabilities(), afi_safi)
    }
}

/// Whether an OPEN with `capabilities` advertises `afi_safi`.
///
/// A Multiprotocol Extensions capability (RFC 4760 §8) names it; an OPEN with
/// none carries IPv4 unicast only, the family of base BGP-4 (RFC 4271).
pub(super) fn offers_family(capabilities: &[Capability], afi_safi: AfiSafi) -> bool {
    let mut families = capabilities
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
