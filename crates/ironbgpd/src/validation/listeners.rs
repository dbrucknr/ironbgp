//! The TCP ports the daemon listens on: each must be usable, and no two may
//! claim the same one on addresses that overlap.

use std::net::IpAddr;

use super::{Report, Subject};
use crate::config::DaemonConfig;

/// A TCP listener the daemon will open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Listener {
    /// The key that sets its port.
    key: &'static str,
    port: u16,
    /// The addresses it binds. `None` is every address of both families, as
    /// the BGP listener does (one socket each for IPv4 and IPv6).
    address: Option<IpAddr>,
}

impl Listener {
    /// Whether a second listener on the same port would find an address of
    /// this one taken.
    ///
    /// A wildcard address overlaps every address of its family; two specific
    /// addresses overlap only when equal. Where `dual_stack`
    /// ([`ipv6_sockets_accept_ipv4`]), `::` overlaps every IPv4 address too,
    /// and an IPv4-mapped address is the IPv4 address it holds.
    fn overlaps(&self, other: &Self, dual_stack: bool) -> bool {
        let (Some(a), Some(b)) = (self.address, other.address) else {
            return true;
        };
        let (a, b) = if dual_stack {
            (a.to_canonical(), b.to_canonical())
        } else {
            (a, b)
        };
        let covers = |a: IpAddr, b: IpAddr| {
            a.is_unspecified() && (a.is_ipv4() == b.is_ipv4() || (dual_stack && a.is_ipv6()))
        };
        a == b || covers(a, b) || covers(b, a)
    }

    /// Whether the two clash only because an IPv6 socket accepts IPv4.
    fn overlaps_across_families(&self, other: &Self) -> bool {
        self.overlaps(other, true) && !self.overlaps(other, false)
    }
}

/// Whether an IPv6 listener of the daemon also takes its port on IPv4.
///
/// The management, metrics and health listeners are bound by the standard
/// library and Tokio, neither of which sets `IPV6_V6ONLY` on a TCP socket, so
/// they get the system's default (Linux: `net.ipv6.bindv6only`, `0` unless
/// changed). It is read from a new socket, which is not bound. If none can be
/// made (a host without IPv6, where an IPv6 listener fails anyway) the answer
/// is the usual default, since the file may be checked on another host than
/// the daemon's.
///
/// The BGP listener does set the option, and is modelled as every address.
fn ipv6_sockets_accept_ipv4() -> bool {
    use socket2::{Domain, Protocol, Socket, Type};
    Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))
        .and_then(|socket| socket.only_v6())
        .map_or(true, |only_v6| !only_v6)
}

/// The listeners `config` asks for. Management is `[daemon.management]`'s
/// address; the BGP listener takes every address; metrics and health bind
/// `metrics_address` and `health_address`. Metrics come from
/// [`DaemonConfig::metrics_endpoint`], the endpoint startup binds, so the two
/// cannot disagree.
fn of(config: &DaemonConfig) -> Vec<Listener> {
    let mut all = vec![
        Listener {
            key: "bgp_port",
            port: config.bgp_port,
            address: None,
        },
        Listener {
            key: "grpc_port",
            port: config.grpc_port,
            address: Some(config.management.address),
        },
    ];
    if let Some(endpoint) = config.metrics_endpoint() {
        all.push(Listener {
            key: "metrics_port",
            port: endpoint.port(),
            address: Some(endpoint.bind().ip()),
        });
    }
    if let Some(port) = config.health_port {
        all.push(Listener {
            key: "health_port",
            port,
            address: Some(config.health_address),
        });
    }
    all
}

pub(super) fn check(config: &DaemonConfig, report: &mut Report) {
    check_where(config, ipv6_sockets_accept_ipv4(), report);
}

/// [`check`] on a host whose IPv6 sockets accept IPv4 if `dual_stack`.
pub(super) fn check_where(config: &DaemonConfig, dual_stack: bool, report: &mut Report) {
    let listeners = of(config);
    for listener in &listeners {
        if listener.port == 0 {
            // Valid to bind, so tests use it; useless to anyone who has to
            // reach the daemon, since the port is chosen by the OS.
            report.warning(
                Subject::Daemon(listener.key),
                "0 binds an unpredictable port that peers and probes cannot be told about",
            );
        }
    }
    for (i, a) in listeners.iter().enumerate() {
        for b in &listeners[i + 1..] {
            if a.port != 0 && a.port == b.port && a.overlaps(b, dual_stack) {
                let why = if a.overlaps_across_families(b) {
                    " (an IPv6 listener takes its port on IPv4 as well unless \
                     net.ipv6.bindv6only is 1)"
                } else {
                    ""
                };
                report.error(
                    Subject::Daemon(b.key),
                    format!(
                        "port {} is also {}'s: two listeners cannot share a port on \
                         addresses that overlap{why}",
                        b.port, a.key
                    ),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listener(address: Option<&str>) -> Listener {
        Listener {
            key: "k",
            port: 1,
            address: address.map(|a| a.parse().unwrap()),
        }
    }

    #[test]
    fn addresses_overlap_by_equality_or_a_wildcard_of_the_same_family() {
        for dual_stack in [false, true] {
            let overlaps = |a, b| listener(a).overlaps(&listener(b), dual_stack);
            assert!(overlaps(None, Some("192.0.2.1")));
            assert!(overlaps(Some("192.0.2.1"), Some("192.0.2.1")));
            assert!(overlaps(Some("0.0.0.0"), Some("127.0.0.1")));
            assert!(overlaps(Some("::"), Some("::1")));
            assert!(!overlaps(Some("127.0.0.1"), Some("192.0.2.1")));
            assert!(!overlaps(Some("0.0.0.0"), Some("::1")));
            assert!(!overlaps(Some("::1"), Some("::2")));
            assert!(!overlaps(Some("::1"), Some("127.0.0.1")));
        }
    }

    /// RFC 3493 §5.3: without `IPV6_V6ONLY` an IPv6 socket is used for IPv4
    /// too, as IPv4-mapped addresses; with it, for IPv6 only.
    #[test]
    fn the_ipv6_wildcard_overlaps_ipv4_only_where_sockets_are_dual_stack() {
        for other in ["0.0.0.0", "127.0.0.1", "192.0.2.1", "::ffff:127.0.0.1"] {
            for (a, b) in [("::", other), (other, "::")] {
                let (a, b) = (listener(Some(a)), listener(Some(b)));
                assert!(a.overlaps(&b, true), "{a:?} {b:?}");
                if !other.contains(':') {
                    assert!(!a.overlaps(&b, false), "{a:?} {b:?}");
                }
            }
        }
        let (mapped, v4) = (
            listener(Some("::ffff:127.0.0.1")),
            listener(Some("127.0.0.1")),
        );
        assert!(mapped.overlaps(&v4, true));
        assert!(!mapped.overlaps(&v4, false));
    }

    /// The model against the kernel: two listeners bound as the daemon binds
    /// them (`std::net::TcpListener::bind`) clash exactly where
    /// [`Listener::overlaps`] says, whatever `net.ipv6.bindv6only` is here.
    ///
    /// Another process may hold the port at the second address, so a pair
    /// that should fit is given other ports to try; one that should clash
    /// must do so on the first.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_agrees_about_which_listeners_clash() {
        use std::{io::ErrorKind, net::TcpListener};
        let dual_stack = ipv6_sockets_accept_ipv4();
        let mut addresses = vec!["::", "::1", "0.0.0.0", "127.0.0.1", "127.0.0.2"];
        if dual_stack {
            // An IPv6-only socket cannot be bound to one at all.
            addresses.push("::ffff:127.0.0.1");
        }
        let second_fits = |a: &str, b: &str| {
            let first = TcpListener::bind((a, 0)).unwrap();
            match TcpListener::bind((b, first.local_addr().unwrap().port())) {
                Ok(_) => true,
                Err(e) if e.kind() == ErrorKind::AddrInUse => false,
                Err(e) => panic!("cannot bind {b}: {e}"),
            }
        };
        for a in &addresses {
            for b in &addresses {
                let clash = listener(Some(a)).overlaps(&listener(Some(b)), dual_stack);
                let fits = if clash {
                    second_fits(a, b)
                } else {
                    (0..20).any(|_| second_fits(a, b))
                };
                assert_eq!(fits, !clash, "{a} then {b}, dual-stack: {dual_stack}");
            }
        }
    }
}
