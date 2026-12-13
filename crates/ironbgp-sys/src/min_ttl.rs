//! The lowest TTL (IPv4) or hop limit (IPv6) a socket accepts: the receive
//! check of RFC 5082 GTSM.
//!
//! RFC 5082 §3, "Receiving protocol packets": packets of a GTSM-enabled
//! session whose "TTL values are NOT within the expected range" are
//! *Dangerous*, and an implementation "MAY drop packets classified as
//! Dangerous". On Linux the kernel does that drop itself once a minimum is
//! set on the socket:
//!
//! - IPv4, `setsockopt(IPPROTO_IP, IP_MINTTL)` (Linux 2.6.34). `tcp_v4_rcv`
//!   drops a segment whose `iph->ttl` is below the socket's `min_ttl`
//!   (`SKB_DROP_REASON_TCP_MINTTL`, counted as `TCPMinTTLDrop` in
//!   `/proc/net/netstat`).
//! - IPv6, `setsockopt(IPPROTO_IPV6, IPV6_MINHOPCOUNT)` (Linux 2.6.35).
//!   `tcp_v6_rcv` does the same with `hdr->hop_limit` and
//!   `min_hopcount`.
//!
//! Both take an `int` from 0 to 255 (`do_ip_setsockopt`: `if (val < 0 || val >
//! 255) goto e_inval;`, and the same bound in `do_ipv6_setsockopt`); 0 turns
//! the check off. Segments that are dropped get no reply, so a peer whose
//! packets arrive with too low a TTL sees its retransmissions time out.
//!
//! Like [`crate::tcp`], this module only reports what happened. A minimum
//! that cannot be set is [`MinTtlError::Unsupported`], never success: what to
//! do then is the caller's policy.

use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;

/// The IP version of a socket's address family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpFamily {
    /// `AF_INET`: the option is `IP_MINTTL`.
    V4,
    /// `AF_INET6`: the option is `IPV6_MINHOPCOUNT`.
    V6,
}

/// Whether this build can set a minimum TTL at all. `false` on every OS
/// other than Linux, where [`set_min_ttl`] always returns
/// [`MinTtlUnsupported::Platform`]. Configuration validation reads it so that
/// a GTSM setting the daemon could never enforce stops the start.
pub const MIN_TTL_SUPPORTED: bool = cfg!(target_os = "linux");

/// Why a minimum TTL could not be enforced on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinTtlUnsupported {
    /// This build targets an OS other than Linux; this crate has no adapter
    /// for it.
    Platform,
    /// The kernel rejected the option itself (`ENOPROTOOPT`), as a kernel
    /// older than the option would.
    Kernel {
        /// The raw `errno`.
        errno: i32,
    },
}

impl fmt::Display for MinTtlUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Platform => {
                f.write_str("a minimum received TTL (IP_MINTTL) is only implemented on Linux")
            }
            Self::Kernel { errno } => write!(
                f,
                "the kernel does not support IP_MINTTL / IPV6_MINHOPCOUNT ({})",
                io::Error::from_raw_os_error(*errno)
            ),
        }
    }
}

/// Failure to set a minimum TTL.
#[derive(Debug)]
pub enum MinTtlError {
    /// The host cannot enforce a minimum TTL. Nothing was set.
    Unsupported(MinTtlUnsupported),
    /// `setsockopt` failed for another reason.
    Os(io::Error),
}

impl fmt::Display for MinTtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(why) => write!(f, "minimum TTL cannot be enforced: {why}"),
            Self::Os(e) => write!(f, "setting the minimum TTL failed: {e}"),
        }
    }
}

impl std::error::Error for MinTtlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unsupported(_) => None,
            Self::Os(e) => Some(e),
        }
    }
}

impl From<MinTtlError> for io::Error {
    /// [`MinTtlError::Unsupported`] becomes [`io::ErrorKind::Unsupported`]
    /// with the `MinTtlError` inside; [`MinTtlError::Os`] is returned as is.
    fn from(e: MinTtlError) -> Self {
        match e {
            MinTtlError::Unsupported(_) => io::Error::new(io::ErrorKind::Unsupported, e),
            MinTtlError::Os(e) => e,
        }
    }
}

/// Makes the kernel drop every segment `socket` receives whose TTL (IPv4) or
/// hop limit (IPv6) is below `min`. `0` turns the check off.
///
/// `family` must be the socket's own address family. Setting it on a
/// connected socket covers the segments that arrive after the call, not
/// those already queued on it.
///
/// # Errors
///
/// - [`MinTtlError::Unsupported`] on a non-Linux build, or when the kernel
///   answers `ENOPROTOOPT`.
/// - [`MinTtlError::Os`] for any other failure.
pub fn set_min_ttl(socket: BorrowedFd<'_>, family: IpFamily, min: u8) -> Result<(), MinTtlError> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (socket, family, min);
        Err(MinTtlError::Unsupported(MinTtlUnsupported::Platform))
    }

    #[cfg(target_os = "linux")]
    {
        let (level, name) = linux_option(family);
        linux_setsockopt_int(socket, level, name, libc::c_int::from(min)).map_err(classify)
    }
}

/// The minimum TTL or hop limit set on `socket`, `0` when there is none.
/// For diagnostics and tests: it reads back what the kernel holds.
///
/// # Errors
///
/// [`io::ErrorKind::Unsupported`] on a non-Linux build; otherwise any
/// `getsockopt` error.
pub fn min_ttl(socket: BorrowedFd<'_>, family: IpFamily) -> io::Result<u8> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (socket, family);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            MinTtlError::Unsupported(MinTtlUnsupported::Platform),
        ))
    }

    #[cfg(target_os = "linux")]
    {
        let (level, name) = linux_option(family);
        let value = linux_getsockopt_int(socket, level, name)?;
        u8::try_from(value).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the kernel reported a minimum TTL of {value}, outside 0..=255"),
            )
        })
    }
}

/// Puts the TTL (IPv4) or hop limit (IPv6) `socket` sends with back to the
/// system default, whatever it holds now, for example a value an accepted
/// socket inherited from its listener.
///
/// Linux takes `-1` for both options to mean "the default"
/// (`do_ip_setsockopt`: `if (val != -1 && (val < 1 || val > 255)) goto
/// e_inval;`; `IPV6_UNICAST_HOPS`: `if (val > 255 || val < -1) goto
/// e_inval;`). The socket then follows `net.ipv4.ip_default_ttl` or
/// `net.ipv6.conf.*.hop_limit`, exactly as a socket that was never set does.
///
/// # Errors
///
/// [`io::ErrorKind::Unsupported`] on a non-Linux build, which has no such
/// value; otherwise any `setsockopt` error.
pub fn restore_default_ttl(socket: BorrowedFd<'_>, family: IpFamily) -> io::Result<()> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (socket, family);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            MinTtlError::Unsupported(MinTtlUnsupported::Platform),
        ))
    }

    #[cfg(target_os = "linux")]
    {
        let (level, name) = match family {
            IpFamily::V4 => (libc::IPPROTO_IP, libc::IP_TTL),
            IpFamily::V6 => (libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS),
        };
        linux_setsockopt_int(socket, level, name, -1)
    }
}

#[cfg(target_os = "linux")]
fn linux_option(family: IpFamily) -> (libc::c_int, libc::c_int) {
    match family {
        IpFamily::V4 => (libc::IPPROTO_IP, libc::IP_MINTTL),
        IpFamily::V6 => (libc::IPPROTO_IPV6, libc::IPV6_MINHOPCOUNT),
    }
}

/// The option length passed with an `int` option.
///
/// The kernel reads `IP_MINTTL` and `IPV6_MINHOPCOUNT` as a C `int`. For
/// `IP_MINTTL`, a shorter length is not refused: `do_ip_setsockopt` reads one
/// byte instead (`else if (optlen >= sizeof(char))`), so a wrong length would
/// set a different minimum rather than fail. The value passed is a `c_int`,
/// and this asserts at compile time that it is exactly the length given.
#[cfg(target_os = "linux")]
const INT_OPTLEN: libc::socklen_t = {
    assert!(std::mem::size_of::<libc::c_int>() == 4);
    4
};

#[cfg(target_os = "linux")]
fn linux_setsockopt_int(
    socket: BorrowedFd<'_>,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `socket` is a live descriptor for the duration of the borrow.
    // The kernel reads at most `INT_OPTLEN` bytes from the pointer, which
    // points at `value`, a fully initialised `c_int` of exactly that size
    // (asserted at compile time with `INT_OPTLEN`).
    let ret = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            std::ptr::addr_of!(value).cast::<libc::c_void>(),
            INT_OPTLEN,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn linux_getsockopt_int(
    socket: BorrowedFd<'_>,
    level: libc::c_int,
    name: libc::c_int,
) -> io::Result<libc::c_int> {
    use std::os::fd::AsRawFd;
    let mut value: libc::c_int = 0;
    let mut len = INT_OPTLEN;
    // SAFETY: `socket` is live for the borrow. `value` and `len` are valid
    // and writable for the call. The kernel writes at most `len` bytes
    // through the value pointer, and `len` is the size of `value`
    // (`INT_OPTLEN`); it writes a `socklen_t` through the length pointer,
    // which points at one.
    let ret = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            level,
            name,
            std::ptr::addr_of_mut!(value).cast::<libc::c_void>(),
            &raw mut len,
        )
    };
    if ret == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Sorts a failed `setsockopt` into "the kernel has no such option" and
/// everything else.
#[cfg(any(target_os = "linux", test))]
fn classify(err: io::Error) -> MinTtlError {
    match err.raw_os_error() {
        Some(errno) if errno == libc::ENOPROTOOPT => {
            MinTtlError::Unsupported(MinTtlUnsupported::Kernel { errno })
        }
        _ => MinTtlError::Os(err),
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use super::*;

    fn v4() -> socket2::Socket {
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn v6() -> socket2::Socket {
        socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap()
    }

    #[test]
    fn enoprotoopt_is_unsupported_and_anything_else_is_os() {
        assert!(matches!(
            classify(io::Error::from_raw_os_error(libc::ENOPROTOOPT)),
            MinTtlError::Unsupported(MinTtlUnsupported::Kernel { errno }) if errno == libc::ENOPROTOOPT
        ));
        assert!(matches!(
            classify(io::Error::from_raw_os_error(libc::EINVAL)),
            MinTtlError::Os(_)
        ));
    }

    #[test]
    fn unsupported_becomes_an_unsupported_io_error() {
        let e: io::Error = MinTtlError::Unsupported(MinTtlUnsupported::Platform).into();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    }

    /// A socket set to 255 and then restored sends with what a fresh socket
    /// of its family sends with. The expected value is read from a second,
    /// untouched socket, not assumed to be 64.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_restored_ttl_is_the_fresh_socket_default() {
        for (family, socket, fresh) in [(IpFamily::V4, v4(), v4()), (IpFamily::V6, v6(), v6())] {
            let default = match family {
                IpFamily::V4 => fresh.ttl_v4().unwrap(),
                IpFamily::V6 => fresh.unicast_hops_v6().unwrap(),
            };
            let read = |s: &socket2::Socket| match family {
                IpFamily::V4 => s.ttl_v4().unwrap(),
                IpFamily::V6 => s.unicast_hops_v6().unwrap(),
            };
            match family {
                IpFamily::V4 => socket.set_ttl_v4(255).unwrap(),
                IpFamily::V6 => socket.set_unicast_hops_v6(255).unwrap(),
            }
            assert_eq!(read(&socket), 255, "{family:?} set");
            assert_ne!(default, 255, "the control needs a default other than 255");
            restore_default_ttl(socket.as_fd(), family).unwrap();
            assert_eq!(read(&socket), default, "{family:?} restored");
        }
    }

    /// What is set is what the kernel reports back, for both families and
    /// the ends of the range. A fresh socket has no minimum (0).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_holds_the_minimum_that_was_set() {
        for (family, socket) in [(IpFamily::V4, v4()), (IpFamily::V6, v6())] {
            assert_eq!(
                min_ttl(socket.as_fd(), family).unwrap(),
                0,
                "{family:?} default"
            );
            for min in [255, 254, 1, 0] {
                set_min_ttl(socket.as_fd(), family, min).unwrap();
                assert_eq!(min_ttl(socket.as_fd(), family).unwrap(), min, "{family:?}");
            }
        }
    }

    /// The two options are distinct: setting the IPv4 one on an IPv4 socket
    /// leaves the IPv6 one alone, so `family` really selects the option.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_family_selects_the_option() {
        let socket = v6();
        set_min_ttl(socket.as_fd(), IpFamily::V6, 200).unwrap();
        assert_eq!(min_ttl(socket.as_fd(), IpFamily::V6).unwrap(), 200);
        // IP_MINTTL on an AF_INET6 socket is a different (IPv4-level) option,
        // still unset.
        assert_eq!(min_ttl(socket.as_fd(), IpFamily::V4).unwrap(), 0);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn other_platforms_report_unsupported() {
        let socket = v4();
        assert!(matches!(
            set_min_ttl(socket.as_fd(), IpFamily::V4, 255),
            Err(MinTtlError::Unsupported(MinTtlUnsupported::Platform))
        ));
        assert!(!MIN_TTL_SUPPORTED);
    }
}
