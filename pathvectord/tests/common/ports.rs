//! Ports for a daemon under test to bind.
//!
//! A test that starts `pathvectord` as a process can give it only port numbers,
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
    net::{Ipv6Addr, SocketAddr, TcpListener},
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

/// Binds `[::]:port`, IPv6 only, without listening. No `SO_REUSEADDR`, so no
/// other socket can bind the port on IPv6 while this is held.
fn hold_v6(port: u16) -> std::io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)?;
    socket.set_only_v6(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    Ok(socket)
}
