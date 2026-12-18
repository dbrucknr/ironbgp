//! Rules for the `[daemon]` table.

use std::net::Ipv4Addr;

use super::{
    Report, Subject,
    asn::{self, is_last_asn},
};
use crate::config::DaemonConfig;
use crate::shutdown::ShutdownMode;

/// RFC 4724 §3: the Restart Time field is 12 bits.
const MAX_RESTART_TIME: u16 = 4095;
/// The Linux `local` table, which holds the host's own addresses.
const KERNEL_LOCAL_TABLE: u32 = 255;

fn daemon(field: &'static str) -> Subject {
    Subject::Daemon(field)
}

/// RFC 4271 §4.2: "The Hold Time MUST be either zero or at least three
/// seconds." A speaker that offered 1 or 2 would have its OPEN refused with
/// Unacceptable Hold Time (§6.2).
pub(super) fn check_hold_time(seconds: u16) -> Result<(), String> {
    match seconds {
        1 | 2 => Err(format!(
            "{seconds} is not allowed: the Hold Time MUST be zero or at least three seconds \
             (RFC 4271 §4.2); 0 disables the hold timer"
        )),
        _ => Ok(()),
    }
}

/// RFC 6286 §2.1: "The BGP Identifier is a 4-octet, unsigned, non-zero
/// integer." RFC 4271 §4.2 required an IP host address; RFC 6286 relaxes that
/// to any non-zero value, so only 0.0.0.0 is refused. (Uniqueness within the
/// AS is only knowable against the peer's OPEN, §2.2.)
fn check_bgp_id(id: Ipv4Addr) -> Result<(), &'static str> {
    if id.is_unspecified() {
        Err("0.0.0.0 is zero, and a BGP Identifier must be non-zero (RFC 6286 §2.1)")
    } else {
        Ok(())
    }
}

pub(super) fn check(config: &DaemonConfig, report: &mut Report) {
    check_identity(config, report);
    check_timers(config, report);
    check_fib(config, report);
    check_forwarding_state(config, report);
    check_restart_marker(config, report);
    check_originated_limit(config, report);
    if let Some(rpki) = &config.rpki {
        if rpki.host.trim().is_empty() {
            report.error(
                Subject::Other("[daemon.rpki] host".into()),
                "must name the RTR server",
            );
        }
        if rpki.port == 0 {
            report.error(
                Subject::Other("[daemon.rpki] port".into()),
                "port 0 cannot be dialled",
            );
        }
    }
}

fn check_identity(config: &DaemonConfig, report: &mut Report) {
    if let Err(why) = asn::check_speaker(config.local_as) {
        report.error(daemon("local_as"), why.to_string());
    } else if is_last_asn(config.local_as) {
        // RFC 7300 §5: "implementations MAY generate a warning message".
        report.warning(
            daemon("local_as"),
            format!(
                "AS {} is a reserved \"Last ASN\" (RFC 7300): sessions work, but it is not \
                 meant to be used as one's own AS number, and BGP well-known communities \
                 are written with 65535",
                config.local_as
            ),
        );
    }

    if let Err(why) = check_bgp_id(config.bgp_id) {
        report.error(daemon("bgp_id"), why);
    }

    if let Some(id) = config.confederation_id {
        if let Err(why) = asn::check_speaker(id) {
            report.error(daemon("confederation_id"), why.to_string());
        } else if id == config.local_as {
            report.warning(
                daemon("confederation_id"),
                "equals local_as, the Member-AS Number: the confederation and its only \
                 member would have one number (RFC 5065 §4 distinguishes them)",
            );
        }
    }
}

fn check_timers(config: &DaemonConfig, report: &mut Report) {
    if let Err(why) = check_hold_time(config.hold_time) {
        report.error(daemon("hold_time"), why);
    }

    let restart = config.graceful_restart_time;
    if restart > MAX_RESTART_TIME {
        report.warning(
            daemon("graceful_restart_time"),
            format!(
                "{restart} does not fit the 12-bit Restart Time field (RFC 4724 §3); \
                 {MAX_RESTART_TIME} is advertised"
            ),
        );
    }
    if config.restarting && restart == 0 {
        report.warning(
            daemon("restarting"),
            "has no effect while graceful_restart_time = 0: no Restart State bit is sent",
        );
    }
    // PERSISTENCE.md: peers keep our routes for at most the Restart Time
    // (RFC 4724 §4.2), counted from when the old session dropped, so a hold of
    // the same length cannot be shorter than the time they wait. The time
    // they wait is the one advertised, after the clamp above.
    let advertised = restart.min(MAX_RESTART_TIME);
    if advertised > 0 && config.replay_timeout >= advertised {
        report.warning(
            daemon("replay_timeout"),
            format!(
                "{} is not shorter than the advertised Restart Time ({advertised}): peers \
                 stop holding our routes (RFC 4724 §4.2) before the sessions are allowed \
                 to open",
                config.replay_timeout
            ),
        );
    }
}

fn check_fib(config: &DaemonConfig, report: &mut Report) {
    if let Err(missing) = config.fib_tables() {
        report.error(daemon("fib_table"), missing.to_string());
    }
    if config.fib_required && !config.fib_install {
        report.error(
            daemon("fib_required"),
            "true needs routes installed, but fib_install = false",
        );
    }
    if config.fib_install && config.fib_table == KERNEL_LOCAL_TABLE {
        report.warning(
            daemon("fib_table"),
            "255 is the Linux `local` table, which holds this host's own addresses and is \
             consulted before every other; BGP routes do not belong there",
        );
    }
}

/// ADR-027 and ADR-073: `forwarding_state_after_restart` and
/// `forwarding_state_after_crash` set the Forwarding State bit, which says the
/// forwarding of our routes "has indeed been preserved during the previous
/// BGP restart" (RFC 4724 §3). RFC 4724 §4.1 lets configuration allow it
/// ("Unless allowed via configuration"); this is what makes that
/// configuration honest, and each missing condition is its own error, for
/// each setting that is on.
fn check_forwarding_state(config: &DaemonConfig, report: &mut Report) {
    if config.forwarding_state_after_restart {
        check_forwarding_state_for("forwarding_state_after_restart", config, report);
    }
    if config.forwarding_state_after_crash.is_on() {
        check_forwarding_state_for("forwarding_state_after_crash", config, report);
    }
}

/// #531, ADR-027's amendment: with `graceful_restart_time > 0` the Graceful
/// Restart capability can carry the Restart State (R) bit, and R must be set
/// after a restart (RFC 4724 §4.1) and clear on a first start (§4.2). Only the
/// restart marker tells the two apart, and it has no default: a path beside
/// the configuration file is often unwritable or not where state is kept, so
/// the operator names it. With 0 the capability is sent without R (and
/// without families), so no marker is needed.
fn check_restart_marker(config: &DaemonConfig, report: &mut Report) {
    #[cfg(test)]
    if crate::daemon::mutants::active(crate::daemon::mutants::Mutant::RestartMarkerNotRequired) {
        return;
    }
    if config.graceful_restart_time > 0 && config.restart_marker.is_none() {
        report.error(
            daemon("restart_marker"),
            "is required when graceful_restart_time > 0: the daemon keeps a marker there to \
             tell a restart from a first start for the Restart State bit (RFC 4724 §4.1, \
             §4.2). Set it to a path on persistent storage the daemon's user can write, such \
             as restart_marker = \"/var/lib/ironbgpd/restart-marker\"; see PILOT_RUNBOOK.md, \
             \"Where the restart marker goes\"",
        );
    }
}

/// ADR-093 (#621): a table that grows without a limit of its own meets one
/// that removes every originated route at once, so leaving it unset is worth a
/// warning; it stays allowed because it is how the daemon has always behaved.
fn check_originated_limit(config: &DaemonConfig, report: &mut Report) {
    let unset = match (
        config.max_originated_routes_v4,
        config.max_originated_routes_v6,
    ) {
        (Some(_), Some(_)) => None,
        (None, Some(_)) => Some("max_originated_routes_v4"),
        (Some(_), None) => Some("max_originated_routes_v6"),
        (None, None) => Some("max_originated_routes_v4/max_originated_routes_v6"),
    };
    if let Some(field) = unset {
        report.warning(
            daemon(field),
            "is not set: nothing limits how many routes the management API can originate. A \
             table that outgrows the receiving router's maximum-prefix limit, or this host's \
             memory, loses every originated route at once; set a limit below both (ADR-093)",
        );
    }
    if !(1..=100).contains(&config.originated_routes_warn_percent) {
        report.error(
            daemon("originated_routes_warn_percent"),
            format!(
                "{} is not a percentage from 1 to 100",
                config.originated_routes_warn_percent
            ),
        );
    }
}

fn check_forwarding_state_for(setting: &'static str, config: &DaemonConfig, report: &mut Report) {
    let field = daemon(setting);
    if config.graceful_restart_time == 0 {
        report.error(
            field.clone(),
            "needs graceful_restart_time > 0: with 0 no address family is listed in the \
             Graceful Restart capability, so there is no Forwarding State bit to set and peers \
             retain nothing (RFC 4724 §3)",
        );
    }
    #[cfg(test)]
    let unchecked =
        crate::daemon::mutants::active(crate::daemon::mutants::Mutant::ReplayTimeoutUnchecked);
    #[cfg(not(test))]
    let unchecked = false;
    if config.replay_timeout == 0 && !unchecked {
        report.error(
            field.clone(),
            "needs replay_timeout > 0: without the replay hold the sessions open, and \
             End-of-RIB goes out, before the controller has replayed, so a peer that kept our \
             routes would remove the ones not yet replayed at End-of-RIB (RFC 4724 §4.2)",
        );
    }
    let advertised = config.graceful_restart_time.min(MAX_RESTART_TIME);
    if advertised > 0 && config.replay_timeout >= advertised {
        report.error(
            field.clone(),
            format!(
                "needs replay_timeout ({}) below the advertised Restart Time ({advertised}): \
                 the downtime, startup, the hold and session establishment must all fit \
                 inside it, or peers delete the retained routes before the session returns \
                 (RFC 4724 §4.2) and the bit protects nothing",
                config.replay_timeout
            ),
        );
    }
    if config.fib_install {
        report.error(
            field.clone(),
            "needs fib_install = false: startup removes the kernel routes the previous run \
             installed, so forwarding through this host is not preserved across a restart \
             (RFC 4724 §4.1: the bit \"can be set only if the forwarding state has indeed been \
             preserved\")",
        );
    }
    if config.shutdown_mode != ShutdownMode::Retain {
        report.error(
            field,
            format!(
                "needs shutdown_mode = \"retain\", not \"{}\": `withdraw` has peers drop our \
                 routes at every stop, so there is nothing for the bit to keep, and the routes \
                 the bit would claim preserved are the ones the stop withdrew",
                config.shutdown_mode
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4271 §4.2: only 1 and 2 are excluded.
    #[test]
    fn hold_time_is_zero_or_at_least_three() {
        for ok in [0, 3, 4, 90, 180, u16::MAX] {
            assert_eq!(check_hold_time(ok), Ok(()), "{ok}");
        }
        for bad in [1, 2] {
            assert!(check_hold_time(bad).is_err(), "{bad}");
        }
    }

    /// RFC 6286 §2.1: non-zero is the whole rule.
    #[test]
    fn bgp_identifier_must_be_non_zero() {
        assert!(check_bgp_id(Ipv4Addr::UNSPECIFIED).is_err());
        // RFC 6286 §2.1 relaxes RFC 4271 §4.2's "valid IP host address", so
        // values that are not host addresses are acceptable.
        for ok in [
            "10.0.0.1",
            "127.0.0.2",
            "0.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert_eq!(check_bgp_id(ok.parse().unwrap()), Ok(()), "{ok}");
        }
    }
}
