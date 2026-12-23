//! The host's own addresses, which RFC 4271 §5.1.3 rules out as next hops: "A
//! BGP speaker SHALL NOT install a route with itself as the next hop."

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use super::{Ipv4Prefix, Ipv6Prefix, is_link_local_v6};

/// Why no route can be installed through an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoNextHop {
    /// It is not reachable (RFC 4271 §9.1.2.1).
    Unresolved,
    /// It is, or is reached through, one of this host's own addresses
    /// (§5.1.3).
    ThisHost,
}

/// The addresses the kernel delivers to this host itself: every one assigned to
/// an interface, and every prefix given to the host with `ip route add local`.
///
/// Two kinds of IPv6 address are never among them, because having one does not
/// tell this host from another:
///
/// - Link-local (`fe80::/10`): unique on one link only (RFC 4291 §2.5.6), and
///   the same one, often `fe80::1`, may be this host's on one interface and a
///   neighbour's on another. A next hop does not say which interface it means.
/// - `::1`: every host's (§2.5.3). A peer may send it as the global address
///   beside the link-local one that is used.
///
/// The kernel refuses a gateway that is either, where it is this host's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnAddresses {
    v4: HashSet<Ipv4Addr>,
    v6: HashSet<Ipv6Addr>,
    /// Whole prefixes: 127.0.0.0/8 and any the operator added. Few.
    v4_prefixes: HashSet<Ipv4Prefix>,
    v6_prefixes: HashSet<Ipv6Prefix>,
}

/// Whether being assigned `addr` tells this host from every other.
pub(super) fn identifies_one_host(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(_) => true,
        IpAddr::V6(a) => !is_link_local_v6(a) && !a.is_loopback(),
    }
}

impl OwnAddresses {
    /// The addresses these prefixes cover; a host prefix is one address.
    #[must_use]
    pub fn new(
        v4: impl IntoIterator<Item = Ipv4Prefix>,
        v6: impl IntoIterator<Item = Ipv6Prefix>,
    ) -> Self {
        let mut own = Self::default();
        for prefix in v4 {
            if prefix.prefix_len() == 32 {
                own.v4.insert(prefix.addr());
            } else {
                own.v4_prefixes.insert(prefix);
            }
        }
        for prefix in v6 {
            if prefix.prefix_len() < 128 {
                own.v6_prefixes.insert(prefix);
            } else if identifies_one_host(prefix.addr().into()) {
                own.v6.insert(prefix.addr());
            }
        }
        own
    }

    /// Whether `addr` is this host's own.
    #[must_use]
    pub fn contains(&self, addr: IpAddr) -> bool {
        identifies_one_host(addr)
            && match addr {
                IpAddr::V4(a) => {
                    self.v4.contains(&a) || self.v4_prefixes.iter().any(|p| p.contains(a))
                }
                IpAddr::V6(a) => {
                    self.v6.contains(&a) || self.v6_prefixes.iter().any(|p| p.contains(a))
                }
            }
    }
}
