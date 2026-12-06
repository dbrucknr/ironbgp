//! Which changes outlive the process, and how saved dynamic peers combine with
//! the config file.

use std::{collections::HashSet, net::IpAddr};

use super::{
    format::Contents,
    policy::{Action, Direction, PerFamily, PolicyLedger},
};
use crate::config::{Config, ExportDefault, ImportDefault, PeerConfig};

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

/// What [`restore`] took from the sidecar, for the daemon to run with.
#[derive(Debug, Default)]
pub(crate) struct Restored {
    /// The `peers` that came from the sidecar rather than the config file.
    pub(crate) dynamic_peers: HashSet<IpAddr>,
    /// Every peer's definition, and the stored policy changes.
    pub(crate) policies: PolicyLedger,
}

/// What an operator should be told about a restore.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RestoreReport {
    /// Saved peers the config file also names: their saved entries have no
    /// effect while it does.
    pub(crate) shadowed: Vec<IpAddr>,
    /// Stored changes whose definition has changed since, with what is now in
    /// force.
    pub(crate) redefined: Vec<(IpAddr, Direction, PerFamily)>,
    /// Stored changes for peers nothing defines. They are kept.
    pub(crate) orphaned: Vec<(IpAddr, Direction)>,
}

/// Applies the sidecar to a configuration, before anything is started from it.
///
/// Saved peers are added; a peer the config file names keeps the config file's
/// settings. Each peer with a stored policy change has its defaults set to what
/// is in force, so that its policies are right from the start.
pub(crate) fn restore(cfg: &mut Config, saved: Contents) -> RestoreReport {
    let local_as = cfg.daemon.local_as;
    let defaults = |peer: &PeerConfig| crate::daemon::policy_defaults(peer, local_as);
    let mut report = RestoreReport::default();
    let mut ledger = PolicyLedger::new(saved.policies);
    for peer in &cfg.peers {
        ledger.define_from_file(peer.address, defaults(peer));
    }
    for peer in saved.peers {
        if cfg.peers.iter().any(|p| p.address == peer.address) {
            report.shadowed.push(peer.address);
        } else {
            ledger.define_dynamic(peer.address, defaults(&peer));
            cfg.restored.dynamic_peers.insert(peer.address);
            cfg.peers.push(peer);
        }
    }

    for stored in ledger.all_stored() {
        let (address, direction) = stored.key();
        let Some(definition) = ledger.definition(address) else {
            report.orphaned.push((address, direction));
            continue;
        };
        let base = definition.of(direction);
        if stored.definition_changed(base) {
            report
                .redefined
                .push((address, direction, stored.effective(base)));
        }
    }
    for peer in &mut cfg.peers {
        apply_stored(peer, &ledger);
    }
    cfg.restored.policies = ledger;
    report
}

/// Writes the actions in force into `peer`'s defaults, for the directions that
/// have a stored change.
pub(crate) fn apply_stored(peer: &mut PeerConfig, ledger: &PolicyLedger) {
    let in_force = |direction| {
        ledger
            .stored(peer.address, direction)
            .and_then(|_| ledger.effective(peer.address, direction))
    };
    if let Some(import) = in_force(Direction::Import) {
        peer.import_default = Some(ImportDefault::from(import.ipv4));
        peer.import_default_v6 = Some(ImportDefault::from(import.ipv6));
    }
    if let Some(export) = in_force(Direction::Export) {
        // One knob for both families; reject if either says so.
        let action = if export.ipv4 == export.ipv6 {
            export.ipv4
        } else {
            Action::Reject
        };
        peer.export_default = Some(ExportDefault::from(action));
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use crate::persistence::StoredPolicy;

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
        let mut peers = config(&["192.0.2.1", "192.0.2.2"]).peers;
        peers[0].remote_as = 64999;

        let report = restore(
            &mut cfg,
            Contents {
                peers,
                policies: vec![],
            },
        );

        assert_eq!(report.shadowed, [ip("192.0.2.1")]);
        let merged: Vec<_> = cfg.peers.iter().map(|p| (p.address, p.remote_as)).collect();
        assert_eq!(merged, [(ip("192.0.2.1"), 65002), (ip("192.0.2.2"), 65002)]);

        let scope = PeerPersistence::with_sidecar(&cfg.peers, &cfg.restored.dynamic_peers);
        assert_eq!(
            scope.of_peer_change(ip("192.0.2.1")),
            Persistence::Ephemeral
        );
        assert_eq!(scope.of_peer_change(ip("192.0.2.2")), Persistence::Durable);
        assert_eq!(scope.of_peer_change(ip("192.0.2.3")), Persistence::Durable);
    }

    #[test]
    fn stored_policies_are_in_the_peers_before_anything_starts() {
        // eBGP peers: RFC 8212 makes both directions reject unless set.
        let mut cfg = config(&["192.0.2.1", "192.0.2.2"]);
        cfg.peers[1].export_default = Some(ExportDefault::Accept);
        let reject = PerFamily::both(Action::Reject);
        let policies = vec![
            // Unchanged definition: the stored accept applies.
            StoredPolicy::new(ip("192.0.2.1"), Direction::Import, Action::Accept, reject),
            // Stored reject, file now says accept: reject wins.
            StoredPolicy::new(ip("192.0.2.2"), Direction::Export, Action::Reject, reject),
            // Nothing defines this one.
            StoredPolicy::new(ip("192.0.2.9"), Direction::Export, Action::Reject, reject),
        ];

        let report = restore(
            &mut cfg,
            Contents {
                peers: vec![],
                policies,
            },
        );

        assert!(matches!(
            cfg.peers[0].import_default,
            Some(ImportDefault::Accept)
        ));
        assert!(matches!(
            cfg.peers[0].import_default_v6,
            Some(ImportDefault::Accept)
        ));
        assert!(cfg.peers[0].export_default.is_none());
        assert!(matches!(
            cfg.peers[1].export_default,
            Some(ExportDefault::Reject)
        ));
        assert_eq!(
            report.redefined,
            [(ip("192.0.2.2"), Direction::Export, reject)]
        );
        assert_eq!(report.orphaned, [(ip("192.0.2.9"), Direction::Export)]);
    }

    #[test]
    fn nothing_is_durable_without_a_sidecar() {
        assert_eq!(
            PeerPersistence::default().of_peer_change(ip("192.0.2.3")),
            Persistence::Ephemeral
        );
    }
}
