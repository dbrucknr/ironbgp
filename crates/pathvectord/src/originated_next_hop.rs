//! Which next hop an origination request may carry for an IPv6 prefix, as pure
//! values: the management API parses into these, so an address that cannot be a
//! `NEXT_HOP` never reaches a RIB.
//!
//! RFC 4760 §3 gives the `MP_REACH_NLRI` next hop "the same" rules as
//! `NEXT_HOP` (RFC 4271 §5.1.3), and RFC 2545 §3 says what it holds for IPv6:
//! "the global IPv6 address of the next hop, potentially followed by the
//! link-local IPv6 address of the next hop."

use std::fmt;
use std::net::Ipv6Addr;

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
    use super::{InvalidNextHopV6, RequestedNextHopV6};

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
