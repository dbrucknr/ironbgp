//! Where the Prometheus scrape endpoint listens.
//!
//! `/metrics` has no authentication or TLS, and its series are labelled by
//! peer address, so who can reach it is the operator's decision. The address
//! is a setting (`[daemon] metrics_address`) and defaults to loopback, as
//! `health_address` and `[daemon.management] address` do. This module is the
//! seam between that setting and the exporter: it holds the address the
//! listener binds and says so, loudly when anyone off the host can reach it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::config::DaemonConfig;

/// The address the endpoint binds when `metrics_address` is not set.
pub(crate) const DEFAULT_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A scrape endpoint that is to be bound: the address and the port together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MetricsEndpoint {
    bind: SocketAddr,
}

impl MetricsEndpoint {
    pub(crate) fn new(address: IpAddr, port: u16) -> Self {
        Self {
            bind: SocketAddr::new(address, port),
        }
    }

    /// What the exporter listens on.
    pub(crate) fn bind(self) -> SocketAddr {
        self.bind
    }

    pub(crate) fn port(self) -> u16 {
        self.bind.port()
    }

    /// Whether hosts other than this one can reach it. A wildcard address
    /// (`0.0.0.0`, `::`) is exposed, as is any address that is not loopback.
    pub(crate) fn is_exposed(self) -> bool {
        !self.bind.ip().is_loopback()
    }

    /// Logs where `/metrics` is served. An exposed endpoint is a warning: the
    /// operator has to restrict it, because the daemon cannot.
    pub(crate) fn announce(self) {
        let bind = self.bind;
        if self.is_exposed() {
            tracing::warn!(
                %bind,
                "Prometheus metrics are served on http://{bind}/metrics, which is not a loopback \
                 address: the endpoint has no authentication or TLS and its series name every \
                 peer, so anything that can reach this port can read them. Restrict it with a \
                 firewall, or set [daemon] metrics_address to a loopback address"
            );
        } else {
            tracing::info!(%bind, "Prometheus metrics listening on http://{bind}/metrics");
        }
    }
}

impl DaemonConfig {
    /// The scrape endpoint to start, or `None` when `metrics_port` is not set.
    /// `metrics_address` only says where it listens; it does not enable it.
    pub(crate) fn metrics_endpoint(&self) -> Option<MetricsEndpoint> {
        self.metrics_port
            .map(|port| MetricsEndpoint::new(self.metrics_address, port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon(extra: &str) -> DaemonConfig {
        let text = format!("local_as = 65001\nbgp_id = \"10.0.0.1\"\n{extra}");
        toml::from_str(&text).unwrap()
    }

    #[test]
    fn the_endpoint_is_off_without_a_port() {
        assert_eq!(daemon("").metrics_endpoint(), None);
        // An address alone does not turn it on.
        assert_eq!(
            daemon("metrics_address = \"0.0.0.0\"").metrics_endpoint(),
            None
        );
    }

    #[test]
    fn the_default_address_is_loopback_and_not_exposed() {
        let endpoint = daemon("metrics_port = 9179").metrics_endpoint().unwrap();
        assert_eq!(endpoint.bind(), "127.0.0.1:9179".parse().unwrap());
        assert!(!endpoint.is_exposed());
    }

    #[test]
    fn an_address_is_taken_from_the_setting() {
        let endpoint = daemon("metrics_port = 9179\nmetrics_address = \"192.0.2.10\"")
            .metrics_endpoint()
            .unwrap();
        assert_eq!(endpoint.bind(), "192.0.2.10:9179".parse().unwrap());
        assert_eq!(endpoint.port(), 9179);
    }

    #[test]
    fn only_loopback_addresses_are_not_exposed() {
        for (address, exposed) in [
            ("127.0.0.1", false),
            ("127.0.0.2", false),
            ("::1", false),
            ("0.0.0.0", true),
            ("::", true),
            ("192.0.2.10", true),
            ("2001:db8::1", true),
            // Not loopback, though it maps one.
            ("::ffff:127.0.0.1", true),
        ] {
            let endpoint = MetricsEndpoint::new(address.parse().unwrap(), 9179);
            assert_eq!(endpoint.is_exposed(), exposed, "{address}");
        }
    }

    #[test]
    fn an_address_that_is_not_an_ip_address_is_refused() {
        for bad in ["\"localhost\"", "\"9179\"", "\"\"", "\"10.0.0.256\"", "7"] {
            let text = format!("local_as = 65001\nbgp_id = \"10.0.0.1\"\nmetrics_address = {bad}");
            assert!(
                toml::from_str::<DaemonConfig>(&text).is_err(),
                "metrics_address = {bad}"
            );
        }
    }
}
