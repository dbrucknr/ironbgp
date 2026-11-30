//! Which changes outlive the process, and how saved dynamic peers combine with
//! the config file.

use std::{collections::HashSet, net::IpAddr};

use crate::config::{Config, PeerConfig};

/// What a pathvectord restart does to a change made over the management API.
///
/// It is the class of a change, not a confirmation that anything has been
/// written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Persistence {
    /// Lost when the process ends.
    Ephemeral,
    /// Saved in the dynamic-peer sidecar and applied again at startup.
    Durable,
    /// Nothing changes, so there is nothing to keep.
    NoState,
}

/// Which peers' `AddPeer` and `RemovePeer` outlive the process.
#[derive(Debug, Default)]
pub(crate) struct PeerPersistence {
    /// The peers in the config file, or `None` without a sidecar.
    static_peers: Option<HashSet<IpAddr>>,
}

impl PeerPersistence {
    /// A daemon with a sidecar. `configured` is every peer it starts with and
    /// `dynamic` those of them that came from the sidecar.
    pub(crate) fn with_sidecar(configured: &[PeerConfig], dynamic: &HashSet<IpAddr>) -> Self {
        Self {
            static_peers: Some(
                configured
                    .iter()
                    .map(|p| p.address)
                    .filter(|a| !dynamic.contains(a))
                    .collect(),
            ),
        }
    }

    /// The class of an `AddPeer` or `RemovePeer` for `address`.
    ///
    /// The config file decides about a peer it names, whatever the sidecar
    /// says, so such a change is lost at the next start.
    pub(crate) fn of_peer_change(&self, address: IpAddr) -> Persistence {
        match &self.static_peers {
            Some(static_peers) if !static_peers.contains(&address) => Persistence::Durable,
            _ => Persistence::Ephemeral,
        }
    }
}

/// Adds the sidecar's peers to the configured ones and records which they are.
///
/// A peer the config file names keeps the config file's settings. Returns
/// those addresses: their sidecar entries have no effect while the config file
/// names them.
pub(crate) fn merge_dynamic_peers(cfg: &mut Config, saved: Vec<PeerConfig>) -> Vec<IpAddr> {
    let mut shadowed = Vec::new();
    for peer in saved {
        if cfg.peers.iter().any(|p| p.address == peer.address) {
            shadowed.push(peer.address);
        } else {
            cfg.dynamic_peer_addresses.insert(peer.address);
            cfg.peers.push(peer);
        }
    }
    shadowed
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn config(peers: &[&str]) -> Config {
        let mut text = String::from("[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n");
        for address in peers {
            writeln!(
                text,
                "[[peers]]\naddress = \"{address}\"\nremote_as = 65002"
            )
            .unwrap();
        }
        toml::from_str(&text).unwrap()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_config_file_wins_and_only_other_changes_are_durable() {
        let mut cfg = config(&["192.0.2.1"]);
        let mut saved = config(&["192.0.2.1", "192.0.2.2"]).peers;
        saved[0].remote_as = 64999;

        let shadowed = merge_dynamic_peers(&mut cfg, saved);

        assert_eq!(shadowed, [ip("192.0.2.1")]);
        let merged: Vec<_> = cfg.peers.iter().map(|p| (p.address, p.remote_as)).collect();
        assert_eq!(merged, [(ip("192.0.2.1"), 65002), (ip("192.0.2.2"), 65002)]);

        let scope = PeerPersistence::with_sidecar(&cfg.peers, &cfg.dynamic_peer_addresses);
        assert_eq!(
            scope.of_peer_change(ip("192.0.2.1")),
            Persistence::Ephemeral
        );
        assert_eq!(scope.of_peer_change(ip("192.0.2.2")), Persistence::Durable);
        assert_eq!(scope.of_peer_change(ip("192.0.2.3")), Persistence::Durable);
    }

    #[test]
    fn nothing_is_durable_without_a_sidecar() {
        assert_eq!(
            PeerPersistence::default().of_peer_change(ip("192.0.2.3")),
            Persistence::Ephemeral
        );
    }
}
