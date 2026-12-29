//! What the daemon's log says about the capabilities it holds.

use std::io;

use ironbgp_sys::{
    Capability::{NetAdmin, NetBindService},
    CapabilitySets,
};

use crate::config::DaemonConfig;

/// The first port any process may bind (Linux `ip-sysctl.rst`,
/// `ip_unprivileged_port_start`: "Default: 1024").
const UNPRIVILEGED_PORTS: &str = "/proc/sys/net/ipv4/ip_unprivileged_port_start";
const DEFAULT_UNPRIVILEGED_PORT: u32 = 1024;

const HELP: &str = "With no-new-privileges, the container runtime itself must start \
                    ironbgpd, not an init or a shell (deploy guide, Privileges)";

/// Says which of the capabilities the daemon uses it holds, at INFO.
pub(crate) fn log_held(held: &io::Result<CapabilitySets>) {
    match held {
        Ok(sets) => tracing::info!(
            net_bind_service = sets.is_effective(NetBindService),
            net_admin = sets.is_effective(NetAdmin),
            "effective capabilities"
        ),
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
        Err(e) => tracing::warn!(
            "could not make the permitted capabilities effective ({e}); binding \
             port 179 or writing kernel routes may fail"
        ),
    }
}

/// Warns of each capability that `daemon` needs and the process does not hold.
/// The bind or the kernel write then fails with only the system's error, and
/// the kernel write not before the first route is installed.
pub(crate) fn warn_missing(held: &io::Result<CapabilitySets>, daemon: &DaemonConfig) {
    let Ok(sets) = held else { return };
    let unprivileged_ports = std::fs::read_to_string(UNPRIVILEGED_PORTS)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(DEFAULT_UNPRIVILEGED_PORT);
    for warning in missing(
        *sets,
        daemon.bgp_port,
        daemon.fib_install,
        unprivileged_ports,
    ) {
        tracing::warn!("{warning}. {HELP}");
    }
}

fn missing(
    sets: CapabilitySets,
    bgp_port: u16,
    fib_install: bool,
    unprivileged_ports: u32,
) -> Vec<String> {
    let mut warnings = Vec::new();
    // Port 0 asks for any free port, which needs nothing.
    if bgp_port != 0
        && u32::from(bgp_port) < unprivileged_ports
        && !sets.is_effective(NetBindService)
    {
        warnings.push(format!(
            "bgp_port {bgp_port} is privileged here and the daemon does not hold \
             CAP_NET_BIND_SERVICE, so it cannot listen on it: grant the capability"
        ));
    }
    if fib_install && !sets.is_effective(NetAdmin) {
        warnings.push(
            "fib_install is on and the daemon does not hold CAP_NET_ADMIN, so the \
             kernel will refuse every route: grant the capability, or set \
             fib_install = false"
                .to_owned(),
        );
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    // Bits by capabilities(7)'s numbers: CAP_NET_BIND_SERVICE 10,
    // CAP_NET_ADMIN 12.
    const BIND: u64 = 1 << 10;
    const ADMIN: u64 = 1 << 12;

    fn holding(effective: u64) -> CapabilitySets {
        CapabilitySets {
            effective,
            permitted: effective,
            inheritable: 0,
        }
    }

    /// Whether `CAP_NET_BIND_SERVICE` and `CAP_NET_ADMIN` are warned of.
    fn named(sets: CapabilitySets, port: u16, fib_install: bool, first: u32) -> (bool, bool) {
        let warnings = missing(sets, port, fib_install, first);
        let has = |name: &str| warnings.iter().any(|w| w.contains(name));
        let named = (has("CAP_NET_BIND_SERVICE"), has("CAP_NET_ADMIN"));
        assert_eq!(
            warnings.len(),
            usize::from(named.0) + usize::from(named.1),
            "{warnings:?}"
        );
        named
    }

    #[test]
    fn each_capability_that_is_needed_and_not_held_is_named() {
        assert_eq!(named(holding(0), 179, true, 1024), (true, true));
        assert_eq!(named(holding(BIND), 179, true, 1024), (false, true));
        assert_eq!(named(holding(ADMIN), 179, true, 1024), (true, false));
        assert_eq!(
            named(holding(BIND | ADMIN), 179, true, 1024),
            (false, false)
        );
    }

    /// Permitted alone does not let a bind or a write through.
    #[test]
    fn a_permitted_capability_that_is_not_effective_is_missing() {
        let sets = CapabilitySets {
            effective: 0,
            permitted: BIND | ADMIN,
            inheritable: 0,
        };
        assert_eq!(named(sets, 179, true, 1024), (true, true));
    }

    /// No warning where the configuration or the host needs none: a port at or
    /// above the first unprivileged one (0 in a Docker network), an ephemeral
    /// port, and no kernel routes.
    #[test]
    fn what_is_not_needed_is_not_named() {
        assert_eq!(named(holding(0), 179, false, 0), (false, false));
        assert_eq!(named(holding(0), 179, false, 179), (false, false));
        assert_eq!(named(holding(0), 179, false, 180), (true, false));
        assert_eq!(named(holding(0), 1179, false, 1024), (false, false));
        assert_eq!(named(holding(0), 0, false, 1024), (false, false));
    }
}
