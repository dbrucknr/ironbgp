//! [`RibSnapshot`]: the read-heavy half of the daemon's routing state.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use ironbgp_rib::{
    LocRib,
    next_hop::{NextHopTreatment, OriginatedNextHop},
};
use ironbgp_types::{Asn, Nlri, PeerType, Role};

/// Immutable-ish snapshot of the read-heavy routing state.
///
/// Stored inside `DaemonState` as an `Arc<RibSnapshot>`. The event loop
/// mutates it via [`Arc::make_mut`](std::sync::Arc::make_mut) (zero-cost when no readers hold a clone;
/// a full deep copy of both Loc-RIBs when one does). Handlers that must walk
/// the table (`list_routes`, `watch_routes`, ...) clone the `Arc` in O(1) and
/// release the outer `RwLock`; that clone is the price of a slow scan.
/// Handlers that only need per-peer facts (`list_peers`, `get_peer`,
/// `watch_peers`) must not take that clone: they read the counters through
/// [`peer_stats`](super::peer_stats) under the read guard, which costs O(peers) and never
/// triggers a copy (issue #106).
#[derive(Clone)]
pub(crate) struct RibSnapshot {
    pub(crate) loc_rib: LocRib<Ipv4Addr>,
    /// IPv6 Loc-RIB — best IPv6 routes, post-import-policy.
    pub(crate) loc_rib_v6: LocRib<Ipv6Addr>,
    /// NLRI set for locally originated IPv4 routes; routes live in `loc_rib`.
    pub(crate) originated_routes: BTreeSet<Nlri<Ipv4Addr>>,
    /// NLRI set for locally originated IPv6 routes; routes live in `loc_rib_v6`.
    pub(crate) originated_routes_v6: BTreeSet<Nlri<Ipv6Addr>>,
    /// Immutable after startup.
    pub(crate) local_as: u32,
    /// Immutable after startup.
    pub(crate) local_bgp_id: Ipv4Addr,
    /// `[daemon] local_ipv6`: the IPv6 next hop of ours for a peer whose
    /// session has no IPv6 address of its own to use, such as one over IPv4
    /// ([`own_next_hop_v6`](Self::own_next_hop_v6)). `None` if not configured.
    /// Immutable after startup.
    pub(crate) local_ipv6: Option<Ipv6Addr>,
    /// Remote AS number for each configured peer; immutable after startup.
    pub(crate) peer_remote_as: HashMap<IpAddr, u32>,
    /// Live session state: present while a peer is Established.
    pub(crate) peer_types: HashMap<IpAddr, PeerType>,
    /// Wall-clock instant at which each peer last reached Established.
    pub(crate) established_at: HashMap<IpAddr, std::time::Instant>,
    /// Negotiated hold-timer value per established peer.
    pub(crate) hold_times: HashMap<IpAddr, u16>,
    /// Derived from `adj_ribs_in[peer].len()`; synced after each mutation.
    pub(crate) prefixes_received: HashMap<IpAddr, usize>,
    /// Derived from `adj_ribs_out[peer].len()`; synced after each propagation.
    pub(crate) prefixes_advertised: HashMap<IpAddr, usize>,
    /// Local TCP address per established peer, captured at connect time.
    ///
    /// The address of ours each peer is sent as its next hop (RFC 4271
    /// §5.1.3), in the family that matches the session's transport: read it
    /// through [`own_next_hop_v4`](Self::own_next_hop_v4) and
    /// [`own_next_hop_v6`](Self::own_next_hop_v6), which supply the fallback
    /// for the other family (ADR-076).
    pub(crate) local_addrs: HashMap<IpAddr, IpAddr>,
    /// Peers configured with `next_hop_self = true`.
    ///
    /// When a peer is in this set, `NEXT_HOP` is rewritten to the local
    /// session address before the route is forwarded, even for iBGP peers.
    /// Immutable after startup.
    pub(crate) next_hop_self_peers: HashSet<IpAddr>,
    /// Peers whose originated-route next hop setting is not the default
    /// (`rewrite` for both families), per address family. Peers that keep the
    /// default are absent. Set when the peer is added, removed with it.
    pub(crate) originated_next_hop: HashMap<IpAddr, OriginatedNextHops>,
    /// Set of configured Route Reflector clients (RFC 4456).
    ///
    /// Empty when this daemon is not acting as a Route Reflector.
    /// Immutable after startup.
    pub(crate) rr_clients: std::collections::HashSet<IpAddr>,
    /// Cluster identifier used in `CLUSTER_LIST` when reflecting routes (RFC 4456).
    ///
    /// Defaults to the 32-bit representation of `bgp_id` when not explicitly
    /// configured. Immutable after startup.
    pub(crate) cluster_id: u32,
    /// RFC 5065 Confederation Identifier, if this daemon is a confederation
    /// Member-AS. `None` disables confederation support entirely. Immutable
    /// after startup.
    pub(crate) confederation_id: Option<u32>,
    /// The Member-AS Numbers of the configured peers that are members of our
    /// confederation (`confederation_member = true` with `confederation_id`
    /// set), from the configuration file and `AddPeer` alike. Not ours. A
    /// route whose OTC is one of them is not sent out of the confederation
    /// (RFC 9234 §5, `outbound::member_as_otc`). Empty without a
    /// confederation. Kept by `DaemonState::refresh_confederation_members`.
    pub(crate) confederation_members: BTreeSet<u32>,
    /// BGP Identifier of each established peer, received in their OPEN message.
    ///
    /// Copied onto each route the peer sends (`Route::peer_bgp_id`), where it
    /// supplies the `ORIGINATOR_ID` when the route is reflected (RFC 4456 §8).
    /// Populated on `Established`; removed on `Terminated`.
    pub(crate) peer_bgp_ids: HashMap<IpAddr, Ipv4Addr>,
    /// Peers that have sent us an IPv4 End-of-RIB marker (RFC 4724 §2).
    /// Cleared on session termination. Used to signal initial sync complete.
    pub(crate) eor_received: HashSet<IpAddr>,
    /// Peers that have sent us an IPv6 unicast EOR marker (RFC 4724 §2).
    pub(crate) eor_received_v6: HashSet<IpAddr>,
    /// Peers that advertised RFC 4724 `GracefulRestart` with a non-zero
    /// `restart_time`. Value is the peer's advertised `restart_time` in seconds.
    ///
    /// Populated on `Established`; removed on `Terminated`. Zero means the peer
    /// either did not advertise the capability or advertised `restart_time = 0`
    /// (EOR-only mode, no stale-route window).
    pub(crate) gr_capable_peers: HashMap<IpAddr, u16>,
    /// Peers whose most-recent OPEN advertised the GracefulRestart
    /// capability at all — including `restart_time == 0` (EOR-only mode).
    ///
    /// Distinct from `gr_capable_peers`, which only tracks `restart_time >
    /// 0` peers for stale-route-retention purposes. RFC 4724 §3 explicitly
    /// recommends advertising the capability with `restart_time == 0` "to
    /// indicate its intention of generating the End-of-RIB marker," and RFC
    /// 4724 §4.1's Restarting-Speaker wait-set (`daemon/deferral.rs`)
    /// excludes only peers that "do not advertise the graceful restart
    /// capability" at all — an EOR-only peer must still be waited on.
    /// Populated on `Established`; removed on `Terminated`.
    pub(crate) gr_advertised_peers: HashSet<IpAddr>,
    /// Peers whose most-recent GracefulRestart capability had the Restart
    /// State (R) bit set, i.e. they advertised that *they themselves* are
    /// currently restarting. RFC 4724 §4.1 excludes such peers from the
    /// Restarting-Speaker's own EOR wait-set, since a peer that is itself
    /// mid-restart cannot be expected to have already re-sent its table.
    /// Populated alongside `gr_advertised_peers` in `on_established`;
    /// removed on `Terminated`.
    pub(crate) gr_peer_restarting: HashSet<IpAddr>,
    /// RFC 9234 BGP Role configured for each peer, if any. Present only for
    /// peers with `role` set in `PeerConfig` — absent means Role capability
    /// negotiation and OTC leak prevention are disabled for that peer
    /// (matching the RFC's own non-strict default). Consulted both when
    /// building each session's OPEN capabilities (including on reconnect,
    /// so Role survives a session reset the same way GR capabilities do)
    /// and when installing this peer's OTC policy terms. Immutable after
    /// startup for static peers; updated by `add_peer`/`remove_peer` for
    /// dynamic peers — mirrors `peer_remote_as`'s lifecycle exactly.
    pub(crate) peer_roles: HashMap<IpAddr, Role>,
    /// The peer's negotiated RFC 9234 BGP Role, extracted from their
    /// advertised Role capability in OPEN. Populated on `Established`;
    /// removed on `Terminated` — mirrors `peer_bgp_ids`'s lifecycle exactly.
    pub(crate) negotiated_roles: HashMap<IpAddr, Role>,
}

/// A peer's [`OriginatedNextHop`] setting for each address family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OriginatedNextHops {
    pub(crate) v4: OriginatedNextHop,
    pub(crate) v6: OriginatedNextHop,
}

/// The peer's originated-route settings, or `None` when both are the default.
pub(super) fn originated_next_hops(peer: &crate::config::PeerConfig) -> Option<OriginatedNextHops> {
    let settings = OriginatedNextHops {
        v4: peer.originated_next_hop_v4,
        v6: peer.originated_next_hop_v6,
    };
    (settings != OriginatedNextHops::default()).then_some(settings)
}

impl RibSnapshot {
    /// The AS a route carries when it leaves us: the Confederation
    /// Identifier for a member of a confederation (RFC 5065 §4.1), else our
    /// own.
    pub(crate) fn public_as(&self) -> Asn {
        Asn::new(self.confederation_id.unwrap_or(self.local_as))
    }

    /// How `peer`'s session treats the `NEXT_HOP` of an IPv4 route.
    pub(crate) fn next_hop_treatment_v4(&self, peer: &IpAddr) -> NextHopTreatment {
        NextHopTreatment::new(
            self.next_hop_self_peers.contains(peer),
            self.originated_next_hop
                .get(peer)
                .map_or_else(OriginatedNextHop::default, |o| o.v4),
        )
    }

    /// How `peer`'s session treats the `NEXT_HOP` of an IPv6 route.
    pub(crate) fn next_hop_treatment_v6(&self, peer: &IpAddr) -> NextHopTreatment {
        NextHopTreatment::new(
            self.next_hop_self_peers.contains(peer),
            self.originated_next_hop
                .get(peer)
                .map_or_else(OriginatedNextHop::default, |o| o.v6),
        )
    }

    /// The `CLUSTER_ID` to reflect routes with, or `None` when this speaker is
    /// not a route reflector (RFC 4456).
    pub(super) fn reflector_cluster_id(&self) -> Option<u32> {
        (!self.rr_clients.is_empty()).then_some(self.cluster_id)
    }

    /// The address of ours that `peer` is sent as the `NEXT_HOP` of an IPv4
    /// route where this speaker puts its own (ADR-076): the session's local
    /// address when the session runs over IPv4 (RFC 4271 §5.1.3, "the IP
    /// address of the interface that the speaker uses to establish the BGP
    /// connection"). `None` otherwise, and routes that need one are not sent
    /// to `peer`, as for IPv6.
    ///
    /// An IPv4 route cannot carry the IPv6 session address: that needs RFC
    /// 8950's Extended Next Hop Encoding, which this speaker does not
    /// negotiate. Nor is the BGP Identifier used in its place (as it was
    /// before #686): RFC 6286 §2.1 makes it "a 4-octet, unsigned, non-zero
    /// integer", which need not be "a valid IP host address" (RFC 4271 §6.3)
    /// or one the peer can reach, and a receiver treats an UPDATE with such a
    /// next hop as withdrawn (RFC 7606 §3(e)).
    pub(crate) fn own_next_hop_v4(&self, peer: &IpAddr) -> Option<Ipv4Addr> {
        match self.local_addrs.get(peer).map(IpAddr::to_canonical) {
            Some(IpAddr::V4(address)) => Some(address),
            Some(IpAddr::V6(_)) => None,
            None => self.injected_session_next_hop_v4(peer),
        }
    }

    /// No session address is known: the peer has no session, or its
    /// transport did not report one (`SessionInfo::local_addr`). There is
    /// then no address of ours to send.
    #[cfg(not(test))]
    #[allow(clippy::unused_self)]
    fn injected_session_next_hop_v4(&self, _peer: &IpAddr) -> Option<Ipv4Addr> {
        None
    }

    /// In unit tests an established session comes from an injected transport,
    /// which reports no local address (`SessionInfo::local_addr` is `None`
    /// "for injected (test) transports that bypass real TCP"). The tests
    /// written before #686 model such a session as running over IPv4 from the
    /// router ID, so it stands in for the address a real TCP session always
    /// has. Only for an established peer: the rule for one with no session,
    /// and for a session over IPv6, is the production one. Tests of the rule
    /// itself give their sessions addresses.
    #[cfg(test)]
    fn injected_session_next_hop_v4(&self, peer: &IpAddr) -> Option<Ipv4Addr> {
        self.peer_types
            .contains_key(peer)
            .then_some(self.local_bgp_id)
    }

    /// The address of ours that `peer` is sent as the next hop of an IPv6
    /// route where this speaker puts its own (ADR-076): the session's local
    /// address when the session runs over IPv6 and that address may stand
    /// alone in the next hop (RFC 4271 §5.1.3), else `local_ipv6`. `None`:
    /// this peer has no IPv6 next hop of ours, and routes that need one are
    /// not sent to it.
    ///
    /// A link-local session address is never used: RFC 2545 §3 requires "the
    /// global IPv6 address of the next hop, potentially followed by the
    /// link-local IPv6 address", so a link-local address may only follow a
    /// global one (issue #384).
    pub(crate) fn own_next_hop_v6(&self, peer: &IpAddr) -> Option<Ipv6Addr> {
        match self.local_addrs.get(peer).map(IpAddr::to_canonical) {
            Some(IpAddr::V6(address)) if may_stand_alone_as_next_hop(address) => Some(address),
            _ => self.local_ipv6,
        }
    }
}

/// Whether `address` may be the only address in an IPv6 next hop: not `::`
/// (RFC 4271 §6.3, "a valid IP host address"), not multicast, and not
/// link-local (RFC 2545 §3).
fn may_stand_alone_as_next_hop(address: Ipv6Addr) -> bool {
    !address.is_unspecified() && !address.is_multicast() && !address.is_unicast_link_local()
}
