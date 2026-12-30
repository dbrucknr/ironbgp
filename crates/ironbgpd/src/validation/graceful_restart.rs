//! Graceful Restart settings that are valid, and look right, but lose our
//! routes at the peer. Warnings only: each describes a choice an operator may
//! have made on purpose.
//!
//! Each rule names one cause, and stays silent where another rule (or an
//! error) already names it. The set-up they point to, and the reasons, are in
//! `docs/src/deploy/graceful-restart.md`.

use std::time::Duration;

use super::{Report, Subject};
use crate::{
    config::{Config, DaemonConfig, PeerConfig},
    persistence::Action,
    shutdown::ShutdownMode,
};

/// RFC 4724 §3: the Restart Time field is 12 bits.
pub(super) const MAX_RESTART_TIME: u16 = 4095;

/// The page every message here ends with.
pub(super) const PAGE: &str = "docs/src/deploy/graceful-restart.md";

/// The Restart Time sent for `graceful_restart_time`: how long peers keep our
/// routes, from the moment the old session ended (RFC 4724 §4.2).
pub(super) fn advertised_restart_time(graceful_restart_time: u16) -> u16 {
    graceful_restart_time.min(MAX_RESTART_TIME)
}

pub(super) fn check(config: &Config, report: &mut Report) {
    let daemon = &config.daemon;
    let originates_only = originates_only(config);
    if daemon.graceful_restart_time == 0 {
        if originates_only {
            report.warning(
                Subject::Daemon("graceful_restart_time"),
                format!(
                    "is 0 (the default): peers drop every route we originate as soon as this \
                     daemon stops, crashes or loses the session. To have them kept, set it to \
                     120 to 300, together with the other settings in {PAGE}"
                ),
            );
        }
        return;
    }
    check_planned_stop(daemon, report);
    if originates_only {
        check_return(daemon, report);
    }
    check_replay_leaves_time(config, report);
}

/// Whether the configuration shows a speaker that only originates: it installs
/// nothing in its kernel, accepts no route by default from any peer, and sends
/// to at least one.
///
/// `fib_install = false` alone does not show it: a route reflector, a route
/// server and a collector have it too, and they accept routes. Nor does a limit
/// on originated routes, which `check` asks every configuration to set. A
/// policy set over the API is not in the configuration, so a speaker that
/// depends on one is not recognised, and nothing is said about it.
fn originates_only(config: &Config) -> bool {
    let local_as = config.daemon.local_as;
    let defaults: Vec<_> = config
        .peers
        .iter()
        .map(|peer| crate::daemon::policy_defaults(peer, local_as))
        .collect();
    !config.daemon.fib_install
        && defaults
            .iter()
            .all(|d| d.import.ipv4 == Action::Reject && d.import.ipv6 == Action::Reject)
        && defaults
            .iter()
            .any(|d| d.export.ipv4 == Action::Accept || d.export.ipv6 == Action::Accept)
}

/// Whether the Forwarding State bit may be set on the first OPEN after some
/// restart.
fn claims_forwarding_state(daemon: &DaemonConfig) -> bool {
    daemon.forwarding_state_after_restart || daemon.forwarding_state_after_crash.is_on()
}

/// `withdraw` has peers drop our routes at every stop (RFC 8538 §3.1, RFC 4724
/// §4), whatever the Restart Time.
///
/// Not said of a host that forwards (`fib_install = true`): its stop removes
/// the kernel routes, so peers are right to stop using it. With a Forwarding
/// State setting, `withdraw` is already an error.
fn check_planned_stop(daemon: &DaemonConfig, report: &mut Report) {
    if daemon.shutdown_mode == ShutdownMode::Withdraw
        && !daemon.fib_install
        && !claims_forwarding_state(daemon)
    {
        report.warning(
            Subject::Daemon("shutdown_mode"),
            format!(
                "is \"withdraw\" (the default): every planned stop or restart tells peers to \
                 drop our routes at once, whatever graceful_restart_time says. To have them \
                 kept, set shutdown_mode = \"retain\"; see {PAGE}"
            ),
        );
    }
}

/// RFC 4724 §4.2: once the session is back, if the Forwarding State bit "is not
/// set in the newly received Graceful Restart Capability, [...] then the
/// Receiving Speaker MUST immediately remove all the stale routes from the peer
/// that it is retaining for that address family".
fn check_return(daemon: &DaemonConfig, report: &mut Report) {
    if !claims_forwarding_state(daemon) {
        report.warning(
            Subject::Daemon("forwarding_state_after_crash"),
            format!(
                "is not set: after this daemon restarts or crashes, peers drop the routes they \
                 kept as soon as the session returns (RFC 4724 §4.2), until each is sent again. \
                 If the routes' next hops forward, or discard, without this host, set it to \
                 \"replay\", which also needs replay_timeout and shutdown_mode = \"retain\"; \
                 see {PAGE}"
            ),
        );
    }
}

/// The hold (`replay_timeout`) and the Restart Time run together, so a replay
/// that uses the whole hold leaves the difference for the downtime before it
/// and the connecting after it. The downtime cannot be known here. The cost of
/// one failed dial can: the peer's `connect_retry_time`. With no more than that
/// left, the retry comes after peers have dropped the routes, even if the
/// downtime was nothing.
///
/// Silent for a hold that is not shorter than the Restart Time (its own
/// warning, in `daemon`), and about a peer whose `connect_retry_time` is too
/// long by itself ([`retry_after_restart_time`]).
fn check_replay_leaves_time(config: &Config, report: &mut Report) {
    let restart = advertised_restart_time(config.daemon.graceful_restart_time);
    let hold = config.daemon.replay_timeout;
    if hold == 0 || hold >= restart {
        return;
    }
    let slowest = config
        .peers
        .iter()
        .filter(|peer| retry_after_restart_time(peer, restart).is_none())
        .max_by_key(|peer| peer.connect_retry());
    let left = Duration::from_secs(u64::from(restart - hold));
    if let Some(peer) = slowest
        && peer.connect_retry() >= left
    {
        report.warning(
            Subject::Daemon("replay_timeout"),
            format!(
                "a replay that uses all {hold} s leaves {} s of the {restart} s that peers keep \
                 our routes (graceful_restart_time), for the downtime and for connecting, and \
                 one failed dial to {} alone costs up to {} s (connect_retry_time). Raise \
                 graceful_restart_time, or lower replay_timeout to what a full replay needs; \
                 see {PAGE}",
                left.as_secs(),
                peer.address,
                peer.connect_retry().as_secs()
            ),
        );
    }
}

/// When the second dial comes after a lost session, in seconds from the loss,
/// if that is too late: not before peers have dropped our routes.
///
/// The first dial comes after `idle_hold_time`. If it fails, at once or by
/// getting no answer, the next comes at most one `connect_retry_time` later:
/// jitter takes up to a quarter off it, at random (RFC 4271 §10), and never
/// adds. A setting is safe only if it is at its longest, so this is the sum of
/// the two. After a restart the downtime takes the place of `idle_hold_time`.
///
/// `None` also for an `idle_hold_time` that is too long by itself: an error.
pub(super) fn retry_after_restart_time(peer: &PeerConfig, restart: u16) -> Option<u64> {
    let first = peer.idle_hold_policy().initial.as_secs();
    let second = first + peer.connect_retry().as_secs();
    let restart = u64::from(restart);
    (first < restart && second >= restart).then_some(second)
}
