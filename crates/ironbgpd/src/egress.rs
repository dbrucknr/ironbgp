//! What may not be advertised, as pure values — the outbound counterpart of
//! `daemon/ingress.rs`.
//!
//! This module decides; it never touches a RIB or a socket. The outbound
//! pipeline applies the decision to the route it is about to advertise, after
//! the peer-specific transforms and export policy, so it judges exactly what
//! would go on the wire.
//!
//! Received routes that break the blocking rules are already rejected on
//! ingress, so a route they block comes from a non-wire source (policy
//! rewrites, injection). The attribute filters ([`advertisable_aggregator`],
//! [`advertisable_extended_communities`]) also apply to received routes.

use std::net::IpAddr;

use ironbgp_types::{Aggregator, AsPath, Asn, ExtendedCommunity, NextHop, PeerType};

/// Why a route must not be advertised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EgressBlock {
    /// RFC 7607 §2: "A BGP speaker MUST NOT originate or propagate a route
    /// with an AS number of zero in the AS_PATH, AS4_PATH, AGGREGATOR, or
    /// AS4_AGGREGATOR attributes." AS4_PATH is derived from AS_PATH, so
    /// checking the latter covers both.
    AsZero,
    /// RFC 9774 §3: "BGP speakers: MUST NOT advertise BGP UPDATE messages
    /// containing AS_SETs or AS_CONFED_SETs". No operator exception is
    /// offered.
    AsSet,
}

impl EgressBlock {
    /// Short reason for logs, with the clause it comes from.
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::AsZero => "AS_PATH contains reserved AS 0 (RFC 7607)",
            Self::AsSet => "AS_PATH contains AS_SET or AS_CONFED_SET (RFC 9774)",
        }
    }
}

/// Checks the AS_PATH about to be advertised.
pub(crate) fn check_as_path(as_path: &AsPath) -> Option<EgressBlock> {
    if as_path.contains(Asn::ZERO) {
        Some(EgressBlock::AsZero)
    } else if as_path.contains_as_set() {
        Some(EgressBlock::AsSet)
    } else {
        None
    }
}

/// The `NEXT_HOP` to advertise to `peer` for a route this speaker originated
/// and was about to send with `next_hop`. `None` means the route must not be
/// advertised to that peer.
///
/// RFC 4271 §5.1.3: "A route originated by a BGP speaker SHALL NOT be
/// advertised to a peer using an address of that peer as NEXT_HOP." The same
/// section gives the replacement: "if the interface address of the router
/// through which the announced network is reachable for the speaker is the
/// internal peer's address, then the BGP speaker SHOULD use its own IP address
/// for the NEXT_HOP attribute". `own` is that address, if this speaker has one
/// in the route's address family.
///
/// `peer` is the address the session is with, the only one known to be the
/// peer's. A peer's address in the other family, or on another interface, is
/// not recognised.
pub(crate) fn originated_next_hop(
    next_hop: NextHop,
    own: Option<NextHop>,
    peer: IpAddr,
) -> Option<NextHop> {
    let is_peers = |candidate: NextHop| match candidate {
        NextHop::V4(address) => peer == IpAddr::V4(address),
        NextHop::V6(address)
        | NextHop::V6WithLinkLocal {
            global: address, ..
        } => peer == IpAddr::V6(address),
    };
    if is_peers(next_hop) {
        own.filter(|&own| !is_peers(own))
    } else {
        Some(next_hop)
    }
}

/// The AGGREGATOR to advertise, if any.
///
/// One naming AS 0 is left off (and with it AS4_AGGREGATOR): RFC 7607 §2
/// forbids propagating it, and the attribute is informational — RFC 7606 §7.7
/// handles a malformed one by discarding the attribute, not the route.
pub(crate) fn advertisable_aggregator(aggregator: Option<Aggregator>) -> Option<Aggregator> {
    aggregator.filter(|agg| agg.asn != Asn::ZERO)
}

/// The extended communities to advertise to a `peer_type` peer.
///
/// RFC 4360 §6: "If a route has a non-transitivity extended community, then
/// before advertising the route across the Autonomous System boundary the
/// community SHOULD be removed from the route. However, the community SHOULD
/// NOT be removed when advertising the route across the BGP Confederation
/// boundary." The T bit (0x40 of the type octet, RFC 4360 §2; RFC 7153 §5.1
/// gives it the same meaning in every Type range) marks a non-transitive one.
///
/// Only an [`External`](PeerType::External) peer is across an AS boundary. A
/// [`ConfedMember`](PeerType::ConfedMember) peer is in another Member-AS of
/// our confederation, which is the confederation boundary the second sentence
/// exempts; a peer outside the confederation is `External`, and to it the
/// confederation is one AS (RFC 5065 §1.2), so the first sentence applies.
///
/// This runs when the wire attributes are built, after export policy, so it
/// judges every community the peer would be sent, including any a policy or
/// an originated route added. An empty result means the attribute is left
/// off: RFC 7606 §7.14 makes an attribute whose length is not "a non-zero
/// multiple of 8" malformed, and its receiver would withdraw the route.
pub(crate) fn advertisable_extended_communities(
    communities: &[ExtendedCommunity],
    peer_type: PeerType,
) -> Vec<ExtendedCommunity> {
    if peer_type == PeerType::External {
        communities
            .iter()
            .copied()
            .filter(ExtendedCommunity::is_transitive)
            .collect()
    } else {
        communities.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use ironbgp_types::AsPathSegment;

    use super::*;

    /// RFC 4271 §5.1.3: an originated route is never sent to a peer with that
    /// peer's address as `NEXT_HOP`; the speaker's own address replaces it.
    #[test]
    fn the_peers_address_is_replaced_by_our_own_or_nothing() {
        let peer4 = Ipv4Addr::new(192, 0, 2, 1);
        let own4 = NextHop::V4(Ipv4Addr::new(192, 0, 2, 2));
        let peer6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let own6 = NextHop::V6("2001:db8::2".parse().unwrap());
        let paired = NextHop::V6WithLinkLocal {
            global: peer6,
            link_local: "fe80::1".parse().unwrap(),
        };

        for (next_hop, own, peer) in [
            (NextHop::V4(peer4), own4, IpAddr::V4(peer4)),
            (NextHop::V6(peer6), own6, IpAddr::V6(peer6)),
            (paired, own6, IpAddr::V6(peer6)),
        ] {
            assert_eq!(originated_next_hop(next_hop, Some(own), peer), Some(own));
            assert_eq!(originated_next_hop(next_hop, None, peer), None);
            // Our own address cannot stand in if it is the peer's too.
            assert_eq!(originated_next_hop(next_hop, Some(next_hop), peer), None);
        }
    }

    #[test]
    fn any_other_next_hop_is_kept() {
        let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        for next_hop in [
            NextHop::V4(Ipv4Addr::new(192, 0, 2, 3)),
            NextHop::V6("2001:db8::1".parse().unwrap()),
        ] {
            assert_eq!(originated_next_hop(next_hop, None, peer), Some(next_hop));
        }
    }

    #[test]
    fn as_zero_in_any_segment_type_blocks() {
        let asns = vec![Asn::new(65001), Asn::ZERO];
        for segment in [
            AsPathSegment::Sequence(asns.clone()),
            AsPathSegment::Set(asns.clone()),
            AsPathSegment::ConfedSequence(asns.clone()),
            AsPathSegment::ConfedSet(asns.clone()),
        ] {
            let path = AsPath::from_segments(vec![segment]);
            assert_eq!(check_as_path(&path), Some(EgressBlock::AsZero), "{path}");
        }
        assert_eq!(check_as_path(&AsPath::new()), None);
        assert_eq!(
            check_as_path(&AsPath::from_sequence(vec![Asn::new(65001)])),
            None
        );
    }

    #[test]
    fn either_set_type_blocks_and_sequences_do_not() {
        let asns = vec![Asn::new(65001)];
        for (segment, want) in [
            (AsPathSegment::Set(asns.clone()), Some(EgressBlock::AsSet)),
            (
                AsPathSegment::ConfedSet(asns.clone()),
                Some(EgressBlock::AsSet),
            ),
            (AsPathSegment::Sequence(asns.clone()), None),
            (AsPathSegment::ConfedSequence(asns.clone()), None),
        ] {
            let path = AsPath::from_segments(vec![segment]);
            assert_eq!(check_as_path(&path), want, "{path}");
        }
    }

    #[test]
    fn only_an_as_zero_aggregator_is_left_off() {
        let agg = |asn| Aggregator {
            asn,
            ip: Ipv4Addr::new(10, 0, 0, 9),
        };
        assert_eq!(advertisable_aggregator(Some(agg(Asn::ZERO))), None);
        assert_eq!(
            advertisable_aggregator(Some(agg(Asn::new(1)))),
            Some(agg(Asn::new(1)))
        );
        assert_eq!(advertisable_aggregator(None), None);
    }
}
