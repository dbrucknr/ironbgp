//! Stored policy changes, and how they combine with a peer's definition.
//!
//! A peer's *definition* is its entry in the config file or, for a peer the
//! file does not name, what `AddPeer` gave. A stored change overrides the
//! definition. If the definition's value for that direction and address family
//! has changed since the change was stored, **reject wins**: the two disagree
//! about a security setting, and neither is known to be newer in intent.
//!
//! `SetImportDefault` sets both families, while the config file can set them
//! apart (`import_default_v6`), so the rule is applied to each family.

use std::{collections::BTreeMap, collections::HashMap, fmt, net::IpAddr};

use pathvector_policy::DefaultAction;
use serde::{Deserialize, Serialize};

/// A default policy action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Accept,
    Reject,
}

impl From<DefaultAction> for Action {
    fn from(action: DefaultAction) -> Self {
        match action {
            DefaultAction::Accept => Self::Accept,
            DefaultAction::Reject => Self::Reject,
        }
    }
}

impl From<Action> for DefaultAction {
    fn from(action: Action) -> Self {
        match action {
            Action::Accept => Self::Accept,
            Action::Reject => Self::Reject,
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Accept => "accept",
            Self::Reject => "reject",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Direction {
    Import,
    Export,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Import => "import",
            Self::Export => "export",
        })
    }
}

/// One direction's default action in each address family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PerFamily {
    pub(crate) ipv4: Action,
    pub(crate) ipv6: Action,
}

impl PerFamily {
    pub(crate) fn both(action: Action) -> Self {
        Self {
            ipv4: action,
            ipv6: action,
        }
    }
}

impl fmt::Display for PerFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ipv4 {}, ipv6 {}", self.ipv4, self.ipv6)
    }
}

/// The defaults a peer's definition gives it, after RFC 8212's rule for an
/// unset value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PolicyDefaults {
    pub(crate) import: PerFamily,
    pub(crate) export: PerFamily,
}

impl PolicyDefaults {
    pub(crate) fn of(&self, direction: Direction) -> PerFamily {
        match direction {
            Direction::Import => self.import,
            Direction::Export => self.export,
        }
    }
}

/// A policy change that was acknowledged, as the sidecar holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredPolicy {
    pub(crate) address: IpAddr,
    pub(crate) direction: Direction,
    pub(crate) action: Action,
    /// What the definition said when the change was stored.
    base_ipv4: Action,
    base_ipv6: Action,
}

impl StoredPolicy {
    pub(crate) fn new(
        address: IpAddr,
        direction: Direction,
        action: Action,
        base: PerFamily,
    ) -> Self {
        Self {
            address,
            direction,
            action,
            base_ipv4: base.ipv4,
            base_ipv6: base.ipv6,
        }
    }

    pub(crate) fn key(&self) -> (IpAddr, Direction) {
        (self.address, self.direction)
    }

    /// Whether the definition now says something else than it did when this
    /// change was stored, in either family.
    pub(crate) fn definition_changed(&self, now: PerFamily) -> bool {
        (now.ipv4, now.ipv6) != (self.base_ipv4, self.base_ipv6)
    }

    /// The actions in force when the definition says `now`.
    pub(crate) fn effective(&self, now: PerFamily) -> PerFamily {
        let resolve = |then: Action, now: Action| {
            if then == now {
                self.action
            } else if self.action == Action::Reject || now == Action::Reject {
                Action::Reject
            } else {
                Action::Accept
            }
        };
        PerFamily {
            ipv4: resolve(self.base_ipv4, now.ipv4),
            ipv6: resolve(self.base_ipv6, now.ipv6),
        }
    }
}

/// The definitions and stored changes of a running daemon. The stored changes
/// mirror the sidecar: it is written first, then this.
#[derive(Debug, Default, Clone)]
pub(crate) struct PolicyLedger {
    /// Peers the config file names. Fixed for the life of the process, whether
    /// or not the peer is currently configured.
    file: HashMap<IpAddr, PolicyDefaults>,
    /// Peers defined by `AddPeer`.
    dynamic: HashMap<IpAddr, PolicyDefaults>,
    stored: BTreeMap<(IpAddr, Direction), StoredPolicy>,
}

impl PolicyLedger {
    pub(crate) fn new(stored: impl IntoIterator<Item = StoredPolicy>) -> Self {
        Self {
            stored: stored.into_iter().map(|p| (p.key(), p)).collect(),
            ..Self::default()
        }
    }

    pub(crate) fn define_from_file(&mut self, address: IpAddr, defaults: PolicyDefaults) {
        self.file.insert(address, defaults);
    }

    /// Records what `AddPeer` gave. The config file's entry, if there is one,
    /// remains the definition: it is what the next start uses.
    pub(crate) fn define_dynamic(&mut self, address: IpAddr, defaults: PolicyDefaults) {
        self.dynamic.insert(address, defaults);
    }

    pub(crate) fn definition(&self, address: IpAddr) -> Option<PolicyDefaults> {
        self.file
            .get(&address)
            .or_else(|| self.dynamic.get(&address))
            .copied()
    }

    /// The actions a start would give the peer in `direction`.
    pub(crate) fn effective(&self, address: IpAddr, direction: Direction) -> Option<PerFamily> {
        let base = self.definition(address)?.of(direction);
        Some(
            self.stored(address, direction)
                .map_or(base, |p| p.effective(base)),
        )
    }

    pub(crate) fn stored(&self, address: IpAddr, direction: Direction) -> Option<StoredPolicy> {
        self.stored.get(&(address, direction)).copied()
    }

    /// Every stored change, ordered by peer and direction.
    pub(crate) fn all_stored(&self) -> impl Iterator<Item = &StoredPolicy> {
        self.stored.values()
    }

    pub(crate) fn store(&mut self, policy: StoredPolicy) {
        self.stored.insert(policy.key(), policy);
    }

    pub(crate) fn clear(&mut self, address: IpAddr, direction: Direction) {
        self.stored.remove(&(address, direction));
    }

    /// Drops what was stored for a dynamic peer that has been removed.
    pub(crate) fn forget_dynamic(&mut self, address: IpAddr) {
        self.dynamic.remove(&address);
        self.stored.retain(|key, _| key.0 != address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::{Accept, Reject};

    fn ip() -> IpAddr {
        "192.0.2.1".parse().unwrap()
    }

    /// The precedence rule, every combination of stored action, value when
    /// stored and value now.
    #[test]
    fn a_stored_change_wins_unless_the_definition_changed_and_then_reject_wins() {
        for (stored, then, now, expected) in [
            (Accept, Accept, Accept, Accept),
            (Accept, Reject, Reject, Accept),
            (Reject, Accept, Accept, Reject),
            (Reject, Reject, Reject, Reject),
            // The definition changed.
            (Accept, Accept, Reject, Reject),
            (Accept, Reject, Accept, Accept),
            (Reject, Accept, Reject, Reject),
            (Reject, Reject, Accept, Reject),
        ] {
            let policy = StoredPolicy::new(ip(), Direction::Import, stored, PerFamily::both(then));
            assert_eq!(
                policy.effective(PerFamily::both(now)),
                PerFamily::both(expected),
                "stored {stored}, was {then}, now {now}"
            );
            assert_eq!(policy.definition_changed(PerFamily::both(now)), then != now);
        }
    }

    #[test]
    fn each_family_is_resolved_on_its_own() {
        let policy = StoredPolicy::new(ip(), Direction::Import, Accept, PerFamily::both(Accept));
        let now = PerFamily {
            ipv4: Accept,
            ipv6: Reject,
        };
        assert_eq!(policy.effective(now), now);
        assert!(policy.definition_changed(now));
    }

    #[test]
    fn the_config_file_definition_outranks_add_peer() {
        let defaults = |a| PolicyDefaults {
            import: PerFamily::both(a),
            export: PerFamily::both(a),
        };
        let mut ledger = PolicyLedger::default();
        ledger.define_from_file(ip(), defaults(Reject));
        ledger.define_dynamic(ip(), defaults(Accept));
        assert_eq!(
            ledger.effective(ip(), Direction::Export),
            Some(PerFamily::both(Reject))
        );
    }
}
