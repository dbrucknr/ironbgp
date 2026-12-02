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
    /// addresses overlap only when equal.
    fn overlaps(&self, other: &Self) -> bool {
        match (self.address, other.address) {
            (None, _) | (_, None) => true,
            (Some(a), Some(b)) if a == b => true,
            (Some(a), Some(b)) => {
                (a.is_unspecified() && a.is_ipv4() == b.is_ipv4())
                    || (b.is_unspecified() && a.is_ipv4() == b.is_ipv4())
            }
        }
    }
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
            if a.port != 0 && a.port == b.port && a.overlaps(b) {
                report.error(
                    Subject::Daemon(b.key),
                    format!(
                        "port {} is also {}'s: two listeners cannot share a port on \
                         addresses that overlap",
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
        let overlaps = |a, b| listener(a).overlaps(&listener(b));
        assert!(overlaps(None, Some("192.0.2.1")));
        assert!(overlaps(Some("192.0.2.1"), Some("192.0.2.1")));
        assert!(overlaps(Some("0.0.0.0"), Some("127.0.0.1")));
        assert!(overlaps(Some("::"), Some("::1")));
        assert!(!overlaps(Some("127.0.0.1"), Some("192.0.2.1")));
        assert!(!overlaps(Some("0.0.0.0"), Some("::1")));
        assert!(!overlaps(Some("::1"), Some("::2")));
    }
}
