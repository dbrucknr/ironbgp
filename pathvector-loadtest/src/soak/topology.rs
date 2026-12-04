//! Who takes part in a run: the peers and their roles, the ports, and the
//! `pathvectord` configuration that describes them.

use std::{
    fmt::Write as _,
    net::Ipv4Addr,
    ops::{Index, IndexMut},
};

use super::{
    speaker::{Peer, Spec},
    workload::{DAEMON_AS, ObserverKind, Pool},
};

/// The hold time every peer offers; the daemon sends KEEPALIVEs every third.
pub const HOLD: u16 = 9;
/// The daemon's `connect_retry_time` for every peer, so that a reset peer is
/// accepted again within seconds.
const CONNECT_RETRY_SECS: u16 = 2;
/// The daemon's `max_idle_hold_time` for every peer. Since PR #383 the daemon
/// refuses a peer while its `IdleHoldTimer` runs (RFC 4271 §8.2.2), and damps
/// a peer whose sessions keep ending within a minute by doubling that hold up
/// to 60 s (§8.1.1 `DampPeerOscillations`). The workload resets the same
/// peers every cycle on purpose, so with the default a reconnect would wait
/// out the damping, longer than any step's deadline.
const MAX_IDLE_HOLD_SECS: u16 = 2;

/// One simulated peer's part in the workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Source1,
    Source2,
    ObserverExternal,
    ObserverInternal,
    /// An external observer that sometimes stops reading.
    SlowPeer,
    FaultySource,
    /// Used once, by the rejected-OPEN hook.
    RejectedOpen,
    /// Used once, by the FSM-error hook.
    FsmError,
}

impl Role {
    pub const ALL: [Self; 8] = [
        Self::Source1,
        Self::Source2,
        Self::ObserverExternal,
        Self::ObserverInternal,
        Self::SlowPeer,
        Self::FaultySource,
        Self::RejectedOpen,
        Self::FsmError,
    ];
    /// Peers that announce routes.
    pub const SOURCES: [Self; 3] = [Self::Source1, Self::Source2, Self::FaultySource];
    /// Peers whose tables are judged.
    pub const OBSERVERS: [Self; 3] = [
        Self::ObserverExternal,
        Self::ObserverInternal,
        Self::SlowPeer,
    ];
    /// Peers the workload keeps established, observers first so that they see
    /// everything the sources announce afterwards.
    pub const LONG_LIVED: [Self; 6] = [
        Self::ObserverExternal,
        Self::ObserverInternal,
        Self::SlowPeer,
        Self::Source1,
        Self::Source2,
        Self::FaultySource,
    ];

    /// A stable number for the role, also the last octet of its address less 2.
    #[must_use]
    pub fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub fn observer_kind(self) -> Option<ObserverKind> {
        match self {
            Self::ObserverExternal | Self::SlowPeer => Some(ObserverKind::External),
            Self::ObserverInternal => Some(ObserverKind::Internal),
            _ => None,
        }
    }

    /// Where a source's own prefixes come from.
    #[must_use]
    pub fn pool(self) -> Pool {
        match self {
            Self::Source1 => Pool::Source1,
            Self::Source2 => Pool::Source2,
            _ => Pool::Faulty,
        }
    }

    #[must_use]
    pub fn spec(self) -> Spec {
        let (name, asn) = match self {
            Self::Source1 => ("source-1", 64501),
            Self::Source2 => ("source-2", 64502),
            Self::ObserverExternal => ("observer-ebgp", 64510),
            Self::ObserverInternal => ("observer-ibgp", DAEMON_AS),
            Self::SlowPeer => ("slow-peer", 64511),
            Self::FaultySource => ("faulty-source", 64503),
            Self::RejectedOpen => ("rejected-open", 64504),
            Self::FsmError => ("fsm-error", 64505),
        };
        let host = u8::try_from(self.index()).expect("eight roles") + 2;
        Spec {
            name,
            addr: Ipv4Addr::new(127, 0, 0, host),
            asn,
            hold: HOLD,
            // Small, so that not reading backs up into the daemon quickly.
            recv_buffer: (self == Self::SlowPeer).then_some(4096),
        }
    }
}

/// The source addresses the peers use, `127.0.0.2` to `127.0.0.9`.
#[must_use]
pub fn peer_addresses() -> Vec<Ipv4Addr> {
    Role::ALL.iter().map(|r| r.spec().addr).collect()
}

/// Every simulated peer, indexed by [`Role`].
pub struct Peers(Vec<Peer>);

impl Default for Peers {
    fn default() -> Self {
        Self(Role::ALL.iter().map(|r| Peer::new(r.spec())).collect())
    }
}

impl Index<Role> for Peers {
    type Output = Peer;

    fn index(&self, role: Role) -> &Peer {
        &self.0[role.index()]
    }
}

impl IndexMut<Role> for Peers {
    fn index_mut(&mut self, role: Role) -> &mut Peer {
        &mut self.0[role.index()]
    }
}

/// The TCP ports one run's daemon listens on.
/// [`Reservation`](super::startup::Reservation) chooses and holds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    pub bgp: u16,
    pub grpc: u16,
    pub metrics: u16,
    pub health: u16,
}

/// The configuration of the daemon under test, with `{bgp_port}`,
/// `{grpc_port}`, `{metrics_port}`, `{health_port}` and `{rtr_port}` left to
/// [`fill_config`]. Fixtures carry their own copy.
#[must_use]
pub fn daemon_config_template() -> String {
    // `fib_table` and `next_hop_table` are left at their defaults, the main
    // table; the `fib_table` fixture covers a table of its own. The harness
    // refuses to run where the daemon could write the kernel table.
    // `health_port` is for the #235 hook; a daemon without it ignores it.
    let mut s = format!(
        "[daemon]\nlocal_as = {DAEMON_AS}\nbgp_id = \"10.255.255.1\"\nbgp_port = {{bgp_port}}\n\
         grpc_port = {{grpc_port}}\nmetrics_port = {{metrics_port}}\nhealth_port = {{health_port}}\n\n\
         [daemon.rpki]\nhost = \"127.0.0.1\"\nport = {{rtr_port}}\nreject_invalid = true\n"
    );
    for role in Role::ALL {
        let spec = role.spec();
        let (import, export) = if role.observer_kind().is_some() {
            ("reject", "accept")
        } else {
            ("accept", "reject")
        };
        let _ = write!(
            s,
            // Port 1: the daemon's own dials are refused, so every session is
            // the one the simulated peer opens. No bound on restarts after a
            // Cease (RFC 4486 §4): sources are reset with one every cycle.
            "\n[[peers]]\naddress = \"{}\"\nport = 1\nremote_as = {}\nhold_time = {HOLD}\n\
             connect_retry_time = {CONNECT_RETRY_SECS}\nmax_idle_hold_time = {MAX_IDLE_HOLD_SECS}\n\
             automatic_retry_limit = 0\nimport_default = \"{import}\"\n\
             export_default = \"{export}\"\n",
            spec.addr, spec.asn
        );
    }
    s
}

/// A configuration template with this run's ports.
#[must_use]
pub fn fill_config(template: &str, ports: Ports, rtr_port: u16) -> String {
    template
        .replace("{bgp_port}", &ports.bgp.to_string())
        .replace("{grpc_port}", &ports.grpc.to_string())
        .replace("{metrics_port}", &ports.metrics.to_string())
        .replace("{health_port}", &ports.health.to_string())
        .replace("{rtr_port}", &rtr_port.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_have_distinct_addresses_and_index_their_own_peer() {
        assert_eq!(
            peer_addresses(),
            (2..=9)
                .map(|n| Ipv4Addr::new(127, 0, 0, n))
                .collect::<Vec<_>>()
        );
        let peers = Peers::default();
        for (i, role) in Role::ALL.into_iter().enumerate() {
            assert_eq!(role.index(), i);
            assert_eq!(peers[role].spec.name, role.spec().name);
        }
        for role in Role::OBSERVERS {
            assert!(role.observer_kind().is_some());
        }
        for role in Role::SOURCES {
            assert_eq!(role.observer_kind(), None);
        }
    }

    #[test]
    fn only_observers_are_exported_to() {
        let toml = fill_config(
            &daemon_config_template(),
            Ports {
                bgp: 1,
                grpc: 2,
                metrics: 3,
                health: 4,
            },
            5,
        );
        assert!(!toml.contains('{'), "every placeholder is filled");
        assert!(!toml.contains("fib_table"), "the default tables");
        assert_eq!(toml.matches("[[peers]]").count(), Role::ALL.len());
        assert_eq!(toml.matches("export_default = \"accept\"").count(), 3);
        assert_eq!(toml.matches("import_default = \"accept\"").count(), 5);
        assert_eq!(
            toml.matches("max_idle_hold_time = 2\nautomatic_retry_limit = 0\n")
                .count(),
            Role::ALL.len(),
            "every peer can come back within seconds, however often it is reset"
        );
    }
}
