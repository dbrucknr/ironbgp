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

    /// Adds what is in one of `a` and `b` and not in the other. Every address
    /// that is this host's by one and not by the other is then
    /// [contained](Self::contains); one that is by both may be too, where a
    /// prefix covers it.
    pub fn add_difference(&mut self, a: &Self, b: &Self) {
        self.v4.extend(a.v4.symmetric_difference(&b.v4));
        self.v6.extend(a.v6.symmetric_difference(&b.v6));
        self.v4_prefixes
            .extend(a.v4_prefixes.symmetric_difference(&b.v4_prefixes));
        self.v6_prefixes
            .extend(a.v6_prefixes.symmetric_difference(&b.v6_prefixes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(v4: &[(&str, u8)], v6: &[(&str, u8)]) -> OwnAddresses {
        OwnAddresses::new(
            v4.iter()
                .map(|(a, len)| Ipv4Prefix::new(a.parse().unwrap(), *len).unwrap()),
            v6.iter()
                .map(|(a, len)| Ipv6Prefix::new(a.parse().unwrap(), *len).unwrap()),
        )
    }

    /// Whatever is in one set only is in the difference, in either order, and
    /// differences add up; an address in both, or in neither, is not.
    #[test]
    fn a_difference_holds_what_only_one_set_has() {
        let a = own(
            &[("10.0.0.1", 32), ("10.0.0.2", 32), ("192.0.2.0", 24)],
            &[("2001:db8::1", 128), ("2001:db8:1::", 48)],
        );
        let b = own(
            &[("10.0.0.2", 32), ("10.0.0.3", 32)],
            &[("2001:db8::1", 128), ("2001:db8::3", 128)],
        );
        for (x, y) in [(&a, &b), (&b, &a)] {
            let mut d = OwnAddresses::default();
            d.add_difference(x, y);
            for addr in [
                "10.0.0.1",
                "10.0.0.3",
                "192.0.2.9",
                "2001:db8::3",
                "2001:db8:1::9",
            ] {
                assert!(d.contains(addr.parse().unwrap()), "{addr}");
            }
            for addr in ["10.0.0.2", "10.0.0.4", "2001:db8::1", "2001:db8::4"] {
                assert!(!d.contains(addr.parse().unwrap()), "{addr}");
            }
            // Back again: what differed on the way still counts.
            d.add_difference(y, x);
            assert!(d.contains("10.0.0.1".parse().unwrap()));
            d.add_difference(&own(&[("10.0.0.4", 32)], &[]), &OwnAddresses::default());
            assert!(d.contains("10.0.0.4".parse().unwrap()));
        }
        let mut same = OwnAddresses::default();
        same.add_difference(&a, &a);
        assert_eq!(same, OwnAddresses::default());
    }
}
