//! Ports for a daemon under test to bind.
//!
//! A test that starts `ironbgpd` as a process can give it only port numbers,
//! not bound sockets, so a port is chosen free and released before the daemon
//! binds it. What these helpers rule out is a port that the test itself, or a
//! socket held on the other address family, makes unusable:
//!
//! - ports chosen together are distinct (two separate requests for a free port
//!   can be given the same one);
//! - a port is free on the IPv4 wildcard and, where the host has IPv6, on the
//!   IPv6 wildcard, which the daemon's BGP listener also binds.
//!
//! Another process can still take a port between its choice and the daemon's
//! bind. Callers that need the daemon to come up retry on a collision the daemon
//! reports (`Site::start`).

// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener},
};

/// How many ports in use on IPv6 alone are passed over before giving up.
const ATTEMPTS: usize = 64;

/// A port nothing is bound to now, on either wildcard address. It is released
/// on return.
pub fn free_port() -> u16 {
    let [port] = free_ports();
    port
}

/// `N` distinct ports, each one that nothing was bound to when it was chosen,
/// on either wildcard address. All are held until all are chosen, then
/// released.
pub fn free_ports<const N: usize>() -> [u16; N] {
    let mut held = Vec::with_capacity(N);
    std::array::from_fn(|_| {
        for _ in 0..ATTEMPTS {
            // The wildcard, so the kernel does not hand out a port that some
            // socket holds on a single IPv4 address either.
            let v4 = TcpListener::bind("0.0.0.0:0").unwrap();
            let port = v4.local_addr().unwrap().port();
            match hold_v6(port) {
                Ok(v6) => {
                    held.push((v4, Some(v6)));
                    return port;
                }
                Err(e) if e.kind() == ErrorKind::AddrInUse => {}
                // No IPv6 on this host: the daemon will not bind it either.
                Err(_) => {
                    held.push((v4, None));
                    return port;
                }
            }
        }
        panic!("no port free on both address families in {ATTEMPTS} tries");
    })
}

/// A port that refuses connections: a dial to it fails at once with
/// `ConnectionRefused`, so a daemon configured to dial it goes from Connect to
/// Active, not to OpenSent.
///
/// A port from [`free_port`] alone is released at once, so another socket can
/// bind it before the daemon dials it: another test's daemon or peer, or a
/// daemon's own listener when its ports are chosen next. The daemon then
/// reaches whatever answers there instead of being refused (#253).
///
/// How far that is ruled out depends on the platform; [`ClosedPort::RESERVED`]
/// says which applies:
///
/// - **Linux:** the port is held for as long as this is, bound on both
///   wildcard addresses, without `SO_REUSEADDR`, and never listened on. No
///   other socket can bind it, and Linux answers a SYN to a bound port with
///   no listener with a reset (checked by `harness.rs::a_closed_port_stays_closed`).
/// - **Elsewhere:** the port is a released free port, as before #253, so it
///   is not reserved. macOS drops, rather than refuses, a SYN to a port that
///   is bound and not listening (TESTING.md, "Ports", seen 2026-12-02), so
///   holding the socket there would turn the refusal into a dial that hangs in
///   Connect and change what the test exercises.
pub struct ClosedPort {
    port: u16,
    _held: Option<(socket2::Socket, Option<socket2::Socket>)>,
}

impl ClosedPort {
    /// Whether the port is held so that no other socket can bind it.
    pub const RESERVED: bool = cfg!(target_os = "linux");

    pub fn bind() -> Self {
        if !Self::RESERVED {
            return Self {
                port: free_port(),
                _held: None,
            };
        }
        for _ in 0..ATTEMPTS {
            let v4 =
                socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
            v4.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())
                .unwrap();
            let port = v4.local_addr().unwrap().as_socket().unwrap().port();
            match hold_v6(port) {
                Ok(v6) => {
                    return Self {
                        port,
                        _held: Some((v4, Some(v6))),
                    };
                }
                Err(e) if e.kind() == ErrorKind::AddrInUse => {}
                Err(_) => {
                    return Self {
                        port,
                        _held: Some((v4, None)),
                    };
                }
            }
        }
        panic!("no port free on both address families in {ATTEMPTS} tries");
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Makes `address:port` refuse connections, and keeps every other socket from
/// binding it, until the socket returned is dropped. The port stays free on
/// other addresses: a number free on one address can be in use on another.
///
/// `None` where [`ClosedPort::RESERVED`] is false: nothing is held.
pub fn hold_closed(address: IpAddr, port: u16) -> std::io::Result<Option<socket2::Socket>> {
    if !ClosedPort::RESERVED {
        return Ok(None);
    }
    let address = SocketAddr::new(address, port);
    let domain = socket2::Domain::for_address(address);
    let socket = socket2::Socket::new(domain, socket2::Type::STREAM, None)?;
    socket.bind(&address.into())?;
    Ok(Some(socket))
}

/// Binds `[::]:port`, IPv6 only, without listening. No `SO_REUSEADDR`, so no
/// other socket can bind the port on IPv6 while this is held.
fn hold_v6(port: u16) -> std::io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)?;
    socket.set_only_v6(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    Ok(socket)
}
