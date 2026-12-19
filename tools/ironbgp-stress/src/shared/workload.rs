//! The routes the load harnesses originate. Each set is disjoint from the
//! others, so a route at the receiver tells which set it came from.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use clap::ValueEnum;

/// The address family of every originated route (`--family`). The sessions
/// stay on IPv4 transport either way; IPv6 routes travel in `MP_REACH_NLRI`
/// (RFC 4760).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Afi {
    Ipv4,
    Ipv6,
}

impl Afi {
    /// The family's name: ironbgpd's `afi` metric label, and the
    /// `family` column of the report and `results/capacity.csv`.
    pub fn label(self) -> &'static str {
        match self {
            Afi::Ipv4 => "ipv4",
            Afi::Ipv6 => "ipv6",
        }
    }
}

/// The IPv6 address `top` (its first 16 bits) followed by `rest`.
pub fn v6(top: u16, rest: u128) -> IpAddr {
    IpAddr::V6(Ipv6Addr::from((u128::from(top) << 112) | rest))
}

/// The most base routes there can be: 32 for each /24 from 128.0.0.0 to
/// 223.255.255.0.
#[allow(dead_code)] // `capacity` goes nowhere near it.
pub const MAX_BASE: u32 = 32 * (96 << 16);

/// The `i`-th prefix of the base set.
///
/// IPv4: one in 32 is a /24 (from 128.0.0.0 up), the rest are host routes
/// (/32, from 16.0.0.0 up): roughly a blocklist of hosts plus a shorter
/// denylist. Both stay clear of the other sets and of multicast (224.0.0.0/4)
/// up to [`MAX_BASE`] routes.
///
/// IPv6, of every 32: 24 /128s (`2a00::/16`, each in its own /64), 7 /64s
/// (`2b00::/16`) and one /48 (`2c00::/16`): hosts, subscriber subnets and
/// sites.
pub fn base_prefix_of(afi: Afi, i: u32) -> (IpAddr, u8) {
    match afi {
        Afi::Ipv4 if i % 32 == 31 => {
            let k = i / 32;
            (IpAddr::V4(Ipv4Addr::from(0x8000_0000_u32 + (k << 8))), 24)
        }
        Afi::Ipv4 => (IpAddr::V4(Ipv4Addr::from(0x1000_0000_u32 + i)), 32),
        Afi::Ipv6 => match i % 32 {
            31 => (v6(0x2c00, u128::from(i / 32) << 80), 48),
            24..=30 => (v6(0x2b00, u128::from(i) << 64), 64),
            _ => (v6(0x2a00, (u128::from(i) << 64) | 1), 128),
        },
    }
}

/// The `j`-th burst prefix, a host route disjoint from the base set
/// (64.0.0.0 up; `2d00::/16`).
pub fn burst_prefix_of(afi: Afi, j: u32) -> (IpAddr, u8) {
    match afi {
        Afi::Ipv4 => (IpAddr::V4(Ipv4Addr::from(0x4000_0000_u32 + j)), 32),
        Afi::Ipv6 => (v6(0x2d00, (u128::from(j) << 64) | 1), 128),
    }
}

pub fn cidr((a, l): (IpAddr, u8)) -> String {
    format!("{a}/{l}")
}

/// The `k`-th change prefix: a host route from 100.64.0.0/10 (IPv6:
/// `fd64::/16`), disjoint from the base set (16.0.0.0 up and 128.0.0.0 up;
/// `2a00::/16` to `2c00::/16`) and the burst set (64.0.0.0 up; `2d00::/16`).
pub fn change_prefix_of(afi: Afi, k: u32) -> IpAddr {
    assert!(k < (1 << 22) - 1, "change prefixes exhausted");
    match afi {
        Afi::Ipv4 => IpAddr::V4(Ipv4Addr::from(0x6440_0001_u32 + k)),
        Afi::Ipv6 => v6(0xfd64, u128::from(k) + 1),
    }
}
