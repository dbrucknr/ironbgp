//! Which next hop an origination request may carry, as pure values: the
//! management API parses into these, so an address that cannot be a `NEXT_HOP`
//! never reaches a RIB.
//!
//! RFC 4271 §6.3: "Syntactic correctness means that the NEXT_HOP attribute
//! represents a valid IP host address." RFC 7606 §3(e) makes a receiver
//! "treat-as-withdraw" an UPDATE that breaks it, which withdraws every route
//! the UPDATE carries, so one bad next hop costs every route that shares its
//! attributes. [`host_next_hop_v4`] is the one IPv4 test: origination refuses
//! what it refuses, and received UPDATEs are judged by it too
//! (`daemon::ingress`).
//!
//! RFC 4760 §3 gives the `MP_REACH_NLRI` next hop "the same" rules as
//! `NEXT_HOP` (RFC 4271 §5.1.3), and RFC 2545 §3 says what it holds for IPv6:
//! "the global IPv6 address of the next hop, potentially followed by the
//! link-local IPv6 address of the next hop."

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

/// Why an IPv4 address cannot be a `NEXT_HOP`: it is not "a valid IP host
/// address" (RFC 4271 §6.3).
///
/// The classes come from the address architecture, not from routing policy:
/// RFC 1122 §3.2.1.3 says which forms are not host addresses, RFC 1112 §4
/// which are not unicast, and the RFC 6890 registry lists them with
/// "Destination" false (0/8, 127/8, 240/4) or as broadcast. Unicast blocks that
/// are special only in where they may be routed (private use, shared,
/// link-local, documentation, benchmarking) still name a host, and are
/// accepted. A directed broadcast cannot be told apart without the subnet's
/// mask, which a speaker does not know for a next hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvalidNextHopV4 {
    /// Not an IPv4 address.
    NotIpv4,
    /// RFC 1122 §3.2.1.3 (a), (b): `{ 0, 0 }` and `{ 0, <Host-number> }`,
    /// "this host on this network", "MUST NOT be sent, except as a source
    /// address". RFC 6890 0.0.0.0/8: Destination false.
    ThisNetwork,
    /// RFC 1122 §3.2.1.3 (g): `{ 127, <any> }` "MUST NOT appear outside a
    /// host". RFC 6890 127.0.0.0/8: Destination false.
    Loopback,
    /// RFC 1112 §4: class D (224.0.0.0/4) identifies a host group, not a host.
    Multicast,
    /// RFC 1122 §3.2.1.3 (c): `{ -1, -1 }`, the limited broadcast, reaches
    /// every host on the network.
    Broadcast,
    /// RFC 1112 §4: class E (240.0.0.0/4) is "reserved for future addressing
    /// modes". RFC 6890 240.0.0.0/4: Destination false.
    Reserved,
}

impl fmt::Display for InvalidNextHopV4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotIpv4 => "not an IPv4 address",
            Self::ThisNetwork => {
                "an address in 0.0.0.0/8 (this network) cannot be a next hop \
                 (RFC 1122 section 3.2.1.3)"
            }
            Self::Loopback => "a loopback address (127.0.0.0/8) cannot be a next hop",
            Self::Multicast => "a multicast address cannot be a next hop",
            Self::Broadcast => "the limited broadcast address cannot be a next hop",
            Self::Reserved => {
                "an address in the reserved block 240.0.0.0/4 cannot be a next hop \
                 (RFC 1112 section 4)"
            }
        })
    }
}

/// `address` if it can be an IPv4 `NEXT_HOP` (RFC 4271 §6.3: "a valid IP host
/// address"); see [`InvalidNextHopV4`] for what cannot.
pub(crate) fn host_next_hop_v4(address: Ipv4Addr) -> Result<Ipv4Addr, InvalidNextHopV4> {
    let [first, ..] = address.octets();
    if first == 0 {
        Err(InvalidNextHopV4::ThisNetwork)
    } else if address.is_loopback() {
        Err(InvalidNextHopV4::Loopback)
    } else if address.is_multicast() {
        Err(InvalidNextHopV4::Multicast)
    } else if address.is_broadcast() {
        Err(InvalidNextHopV4::Broadcast)
    } else if first >= 240 {
        Err(InvalidNextHopV4::Reserved)
    } else {
        Ok(address)
    }
}

/// Parses the `next_hop` of an origination request for an IPv4 prefix. Unlike
/// IPv6 there is no "this speaker" form: an IPv4 route is always originated
/// with an address.
pub(crate) fn parse_next_hop_v4(text: &str) -> Result<Ipv4Addr, InvalidNextHopV4> {
    let address: Ipv4Addr = text.parse().map_err(|_| InvalidNextHopV4::NotIpv4)?;
    host_next_hop_v4(address)
}

/// The next hop asked for when an IPv6 prefix is originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestedNextHopV6 {
    /// An empty string or `::`: this speaker. The route is stored without a
    /// next hop, and each session is sent our own address: its local address
    /// on an IPv6 session, else `local_ipv6` (RFC 4271 §5.1.3: "the BGP
    /// speaker SHOULD use its own IP address"; ADR-076).
    Speaker,
    /// Another next hop, to be resolved and advertised as given.
    Address(GlobalNextHopV6),
}

/// A global IPv6 unicast address, which is what RFC 2545 §3 puts first in the
/// next hop field. RFC 2545 §2 counts every non-link-local scope as global.
///
/// Only [`RequestedNextHopV6::parse`] makes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GlobalNextHopV6(Ipv6Addr);

impl GlobalNextHopV6 {
    pub(crate) const fn address(self) -> Ipv6Addr {
        self.0
    }
}

/// Why a string cannot be the next hop of an IPv6 route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvalidNextHopV6 {
    /// Not an IPv6 address.
    NotIpv6,
    /// RFC 4271 §6.3 requires "a valid IP host address"; a multicast address
    /// names a group, not a host.
    Multicast,
    /// RFC 4291 §2.5.3: `::1` is never sent outside the node it is on.
    Loopback,
    /// RFC 2545 §3: a link-local address only ever follows a global one.
    LinkLocal,
    /// RFC 4291 §2.5.5.2: `::ffff:a.b.c.d` stands for an IPv4 node, so it is
    /// not an IPv6 next hop for unicast.
    Ipv4Mapped,
}

impl fmt::Display for InvalidNextHopV6 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotIpv6 => "not an IPv6 address",
            Self::Multicast => "a multicast address cannot be a next hop",
            Self::Loopback => "the loopback address cannot be a next hop",
            Self::LinkLocal => {
                "a link-local address cannot be a next hop on its own (RFC 2545 section 3)"
            }
            Self::Ipv4Mapped => "an IPv4-mapped address cannot be a next hop",
        })
    }
}

impl RequestedNextHopV6 {
    /// Parses the `next_hop` of an origination request for an IPv6 prefix.
    pub(crate) fn parse(text: &str) -> Result<Self, InvalidNextHopV6> {
        if text.is_empty() {
            return Ok(Self::Speaker);
        }
        let address: Ipv6Addr = text.parse().map_err(|_| InvalidNextHopV6::NotIpv6)?;
        if address.is_unspecified() {
            Ok(Self::Speaker)
        } else if address.is_multicast() {
            Err(InvalidNextHopV6::Multicast)
        } else if address.is_loopback() {
            Err(InvalidNextHopV6::Loopback)
        } else if address.is_unicast_link_local() {
            Err(InvalidNextHopV6::LinkLocal)
        } else if address.to_ipv4_mapped().is_some() {
            Err(InvalidNextHopV6::Ipv4Mapped)
        } else {
            Ok(Self::Address(GlobalNextHopV6(address)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InvalidNextHopV4, InvalidNextHopV6, RequestedNextHopV6, host_next_hop_v4, parse_next_hop_v4,
    };

    /// Issue #686. RFC 4271 §6.3 wants "a valid IP host address". Each class
    /// below is not one, by the RFC named beside it, at both ends of its block.
    #[test]
    fn ipv4_addresses_that_are_not_hosts_are_refused() {
        use InvalidNextHopV4::{Broadcast, Loopback, Multicast, NotIpv4, Reserved, ThisNetwork};
        for (text, why) in [
            ("none", NotIpv4),
            ("", NotIpv4),
            ("2001:db8::1", NotIpv4),
            ("192.0.2.0/24", NotIpv4),
            // RFC 1122 §3.2.1.3 (a), (b); RFC 6890 0.0.0.0/8
            ("0.0.0.0", ThisNetwork),
            ("0.0.0.1", ThisNetwork),
            ("0.255.255.255", ThisNetwork),
            // RFC 1122 §3.2.1.3 (g); RFC 6890 127.0.0.0/8
            ("127.0.0.0", Loopback),
            ("127.0.0.1", Loopback),
            ("127.255.255.255", Loopback),
            // RFC 1112 §4: class D
            ("224.0.0.0", Multicast),
            ("224.0.0.1", Multicast),
            ("239.255.255.255", Multicast),
            // RFC 1122 §3.2.1.3 (c); RFC 6890 255.255.255.255/32
            ("255.255.255.255", Broadcast),
            // RFC 1112 §4: class E; RFC 6890 240.0.0.0/4
            ("240.0.0.0", Reserved),
            ("240.0.0.1", Reserved),
            ("255.255.255.254", Reserved),
        ] {
            assert_eq!(parse_next_hop_v4(text), Err(why), "{text:?}");
        }
    }

    /// Unicast addresses on either side of each refused block, and unicast
    /// blocks RFC 6890 lists for where they may be routed rather than for
    /// whether they name a host: private use, shared, link-local (RFC 3927
    /// §2.7 stops forwarding *to* such an address, not using it as the
    /// neighbour on a link), documentation (the labs' next hops) and
    /// benchmarking.
    #[test]
    fn ipv4_unicast_host_addresses_are_accepted() {
        for text in [
            "1.0.0.0",
            "10.0.0.1",
            "100.64.1.1",
            "126.255.255.255",
            "128.0.0.0",
            "169.254.0.1",
            "172.16.0.1",
            "192.0.2.1",
            "192.0.2.254",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.2",
            "203.0.113.10",
            "223.255.255.255",
        ] {
            let address: std::net::Ipv4Addr = text.parse().unwrap();
            assert_eq!(parse_next_hop_v4(text), Ok(address), "{text}");
            assert_eq!(host_next_hop_v4(address), Ok(address), "{text}");
        }
    }

    #[test]
    fn empty_and_unspecified_mean_this_speaker() {
        for text in ["", "::", "0:0:0:0:0:0:0:0"] {
            assert_eq!(
                RequestedNextHopV6::parse(text),
                Ok(RequestedNextHopV6::Speaker),
                "{text:?}"
            );
        }
    }

    /// RFC 2545 §2: "global and site-local addresses" are both "global" here,
    /// so a unique local address is accepted too.
    #[test]
    fn non_link_local_unicast_is_accepted() {
        for text in ["2001:db8::1", "fd00:3::1", "fec0::1"] {
            let Ok(RequestedNextHopV6::Address(next_hop)) = RequestedNextHopV6::parse(text) else {
                panic!("{text} must be accepted");
            };
            assert_eq!(
                next_hop.address(),
                text.parse::<std::net::Ipv6Addr>().unwrap()
            );
        }
    }

    #[test]
    fn what_cannot_be_a_next_hop_is_refused() {
        use InvalidNextHopV6::{Ipv4Mapped, LinkLocal, Loopback, Multicast, NotIpv6};
        for (text, why) in [
            ("none", NotIpv6),
            (" ", NotIpv6),
            ("192.0.2.1", NotIpv6),
            ("0.0.0.0", NotIpv6),
            ("2001:db8::/32", NotIpv6),
            ("fe80::1%eth0", NotIpv6),
            ("ff02::1", Multicast),
            ("::1", Loopback),
            ("fe80::1", LinkLocal),
            ("febf:ffff::1", LinkLocal),
            ("::ffff:192.0.2.1", Ipv4Mapped),
        ] {
            assert_eq!(RequestedNextHopV6::parse(text), Err(why), "{text:?}");
        }
    }
}
