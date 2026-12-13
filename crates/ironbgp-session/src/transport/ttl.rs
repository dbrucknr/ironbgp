//! The IP TTL (IPv4) or hop limit (IPv6) of a session's connection: eBGP
//! multihop and RFC 5082 GTSM.
//!
//! [`SessionTtl`] is what a session sends with and what it requires on
//! receipt. [`apply`] puts it on a socket, and the session calls it for
//! every connection it uses: on the outbound socket before `connect()`, so
//! the SYN already carries it and the SYN-ACK is already checked, and on an
//! accepted connection before any byte of it is read or written. The
//! decisions, and what cannot be enforced, are in ADR-065.
//!
//! RFC 4271 sets no TTL; §5.1.3 only distinguishes a peer "one IP hop away"
//! from "multihop EBGP". RFC 5082 §3 defines GTSM: "The TTL field in all IP
//! packets used for transmission of messages associated with GTSM-enabled
//! protocol sessions MUST be set to 255", and packets of the session whose
//! TTL is "NOT within the expected range" are Dangerous, which an
//! implementation "MAY drop". Appendix A (non-normative) describes the
//! multi-hop form: "check that the TTL is within a configured number of hops
//! from 255".

use std::fmt;
use std::io;
use std::num::NonZeroU8;
use std::os::fd::AsFd;

pub use ironbgp_sys::min_ttl::{IpFamily, MIN_TTL_SUPPORTED, MinTtlError, MinTtlUnsupported};

/// How many router hops away an RFC 5082 GTSM peer may be: 1 to 254.
///
/// The receive check is "TTL ≥ 256 − hops": 255 for a directly connected
/// peer (`hops = 1`, RFC 5082 §3), 254 for one router between (Appendix A).
/// 255 hops would require only TTL ≥ 1, which every packet that arrives has,
/// so it is not a check and is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GtsmHops(u8);

impl GtsmHops {
    /// The largest accepted value.
    pub const MAX: u8 = 254;

    /// `hops` if it is 1 to [`Self::MAX`].
    #[must_use]
    pub const fn new(hops: u8) -> Option<Self> {
        if hops >= 1 && hops <= Self::MAX {
            Some(Self(hops))
        } else {
            None
        }
    }

    /// The number of hops.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// The lowest TTL accepted: `256 − hops`.
    #[must_use]
    pub const fn min_ttl(self) -> u8 {
        // hops is 1..=254, so this is 2..=255.
        u8::MAX - self.0 + 1
    }
}

/// The TTL a session sends with, and the lowest it accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionTtl {
    /// Leave the operating system's default TTL (Linux:
    /// `net.ipv4.ip_default_ttl`, 64 unless changed) and accept any. The
    /// default for a [`super::SessionConfig`]; the daemon uses it for iBGP.
    #[default]
    OsDefault,
    /// Send with this TTL and accept any. `Hops(1)` is a single-hop eBGP
    /// session; `Hops(n)` is "eBGP multihop n".
    Hops(NonZeroU8),
    /// RFC 5082 GTSM: send with TTL 255 and have the kernel drop every
    /// segment that arrives with a TTL below [`GtsmHops::min_ttl`].
    Gtsm(GtsmHops),
}

impl SessionTtl {
    /// A single-hop session: TTL 1, nothing required on receipt.
    pub const SINGLE_HOP: Self = Self::Hops(NonZeroU8::MIN);

    /// The TTL to set on the socket, or `None` for the operating system's.
    #[must_use]
    pub const fn outbound(self) -> Option<u8> {
        match self {
            Self::OsDefault => None,
            Self::Hops(n) => Some(n.get()),
            Self::Gtsm(_) => Some(u8::MAX),
        }
    }

    /// The lowest TTL accepted, or `None` for no check.
    #[must_use]
    pub const fn min_inbound(self) -> Option<u8> {
        match self {
            Self::Gtsm(hops) => Some(hops.min_ttl()),
            Self::OsDefault | Self::Hops(_) => None,
        }
    }
}

impl fmt::Display for SessionTtl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OsDefault => f.write_str("the OS default TTL"),
            Self::Hops(n) => write!(f, "TTL {n}"),
            Self::Gtsm(hops) => write!(
                f,
                "GTSM: TTL 255, accepting {} and above ({} hop{})",
                hops.min_ttl(),
                hops.get(),
                if hops.get() == 1 { "" } else { "s" }
            ),
        }
    }
}

/// Puts `ttl` on `socket`, a TCP socket of address family `family`.
///
/// The outbound TTL is set with `IP_TTL` or `IPV6_UNICAST_HOPS`; the
/// minimum with [`ironbgp_sys::min_ttl::set_min_ttl`]. For
/// [`SessionTtl::OsDefault`] the outbound TTL is put back to the system
/// default rather than left alone: an accepted socket inherits the
/// listener's TTL 255 (ADR-065), and an iBGP session must not send at 255
/// only because its peer dialled first.
///
/// # Errors
///
/// Any `setsockopt` failure, including [`io::ErrorKind::Unsupported`] when
/// the host cannot enforce the GTSM minimum. The caller must then not use the
/// socket: a GTSM session that does not check what it receives is not one.
pub fn apply<S: AsFd>(socket: &S, family: IpFamily, ttl: SessionTtl) -> io::Result<()> {
    let sock = socket2::SockRef::from(socket);
    match (ttl.outbound(), family) {
        (Some(out), IpFamily::V4) => sock.set_ttl_v4(u32::from(out))?,
        (Some(out), IpFamily::V6) => sock.set_unicast_hops_v6(u32::from(out))?,
        (None, _) => restore_default(socket, family)?,
    }
    if let Some(min) = ttl.min_inbound() {
        ironbgp_sys::min_ttl::set_min_ttl(socket.as_fd(), family, min)?;
    }
    Ok(())
}

/// Linux has an explicit "default" value (-1) that keeps the socket
/// following the sysctl.
#[cfg(target_os = "linux")]
fn restore_default<S: AsFd>(socket: &S, family: IpFamily) -> io::Result<()> {
    ironbgp_sys::min_ttl::restore_default_ttl(socket.as_fd(), family)
}

/// Elsewhere: copy what a fresh socket of the same family sends with.
#[cfg(not(target_os = "linux"))]
fn restore_default<S: AsFd>(socket: &S, family: IpFamily) -> io::Result<()> {
    use socket2::{Domain, Socket, Type};
    let sock = socket2::SockRef::from(socket);
    match family {
        IpFamily::V4 => sock.set_ttl_v4(Socket::new(Domain::IPV4, Type::STREAM, None)?.ttl_v4()?),
        IpFamily::V6 => sock
            .set_unicast_hops_v6(Socket::new(Domain::IPV6, Type::STREAM, None)?.unicast_hops_v6()?),
    }
}

/// The outbound TTL and minimum TTL `socket` holds, as the kernel reports
/// them. For diagnostics and tests.
///
/// # Errors
///
/// Any `getsockopt` failure; [`io::ErrorKind::Unsupported`] for the minimum
/// on a host without one.
pub fn read_back<S: AsFd>(socket: &S, family: IpFamily) -> io::Result<(u8, u8)> {
    let sock = socket2::SockRef::from(socket);
    let out = match family {
        IpFamily::V4 => sock.ttl_v4()?,
        IpFamily::V6 => sock.unicast_hops_v6()?,
    };
    let out = u8::try_from(out).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the kernel reported a TTL of {out}"),
        )
    })?;
    let min = ironbgp_sys::min_ttl::min_ttl(socket.as_fd(), family)?;
    Ok((out, min))
}

/// The [`IpFamily`] of an address.
#[must_use]
pub const fn family_of(ip: std::net::IpAddr) -> IpFamily {
    match ip {
        std::net::IpAddr::V4(_) => IpFamily::V4,
        std::net::IpAddr::V6(_) => IpFamily::V6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 5082 §3 for one hop, Appendix A for more: "TTL within a configured
    /// number of hops from 255". Worked by hand: 1 hop → 255, 2 → 254,
    /// 254 → 2.
    #[test]
    fn gtsm_minimum_is_256_minus_hops() {
        for (hops, min) in [(1, 255), (2, 254), (254, 2)] {
            assert_eq!(GtsmHops::new(hops).unwrap().min_ttl(), min, "{hops} hops");
        }
    }

    #[test]
    fn gtsm_hops_outside_1_to_254_are_refused() {
        assert_eq!(GtsmHops::new(0), None);
        assert_eq!(GtsmHops::new(255), None);
        assert!(GtsmHops::new(1).is_some());
        assert!(GtsmHops::new(254).is_some());
    }

    /// RFC 5082 §3: a GTSM session sends with TTL 255 whatever the number of
    /// hops. Multihop sends its own value and checks nothing.
    #[test]
    fn what_each_setting_sends_and_requires() {
        let two = NonZeroU8::new(2).unwrap();
        assert_eq!(SessionTtl::OsDefault.outbound(), None);
        assert_eq!(SessionTtl::OsDefault.min_inbound(), None);
        assert_eq!(SessionTtl::SINGLE_HOP.outbound(), Some(1));
        assert_eq!(SessionTtl::Hops(two).outbound(), Some(2));
        assert_eq!(SessionTtl::Hops(two).min_inbound(), None);
        let gtsm = SessionTtl::Gtsm(GtsmHops::new(2).unwrap());
        assert_eq!(gtsm.outbound(), Some(255));
        assert_eq!(gtsm.min_inbound(), Some(254));
    }

    #[test]
    fn the_default_setting_is_the_os_default() {
        assert_eq!(SessionTtl::default(), SessionTtl::OsDefault);
    }

    #[cfg(target_os = "linux")]
    fn v4() -> std::net::TcpListener {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap()
    }

    /// The kernel holds what `apply` set, for every setting. The OS default
    /// case reads back the socket's untouched value, so it is compared with a
    /// fresh socket, not with a number.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_sets_what_the_kernel_reads_back_v4() {
        let untouched = read_back(&v4(), IpFamily::V4).unwrap();
        for (ttl, want) in [
            (SessionTtl::OsDefault, untouched),
            (SessionTtl::SINGLE_HOP, (1, 0)),
            (SessionTtl::Hops(NonZeroU8::new(2).unwrap()), (2, 0)),
            (SessionTtl::Gtsm(GtsmHops::new(1).unwrap()), (255, 255)),
            (SessionTtl::Gtsm(GtsmHops::new(3).unwrap()), (255, 253)),
        ] {
            let s = v4();
            apply(&s, IpFamily::V4, ttl).unwrap();
            assert_eq!(read_back(&s, IpFamily::V4).unwrap(), want, "{ttl}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_sets_what_the_kernel_reads_back_v6() {
        let Ok(probe) = std::net::TcpListener::bind("[::1]:0") else {
            // A host with IPv6 disabled has no IPv6 socket to set.
            eprintln!("skipping: no IPv6 loopback");
            return;
        };
        let untouched = read_back(&probe, IpFamily::V6).unwrap();
        for (ttl, want) in [
            (SessionTtl::OsDefault, untouched),
            (SessionTtl::SINGLE_HOP, (1, 0)),
            (SessionTtl::Gtsm(GtsmHops::new(2).unwrap()), (255, 254)),
        ] {
            let s = std::net::TcpListener::bind("[::1]:0").unwrap();
            apply(&s, IpFamily::V6, ttl).unwrap();
            assert_eq!(read_back(&s, IpFamily::V6).unwrap(), want, "{ttl}");
        }
    }
}
