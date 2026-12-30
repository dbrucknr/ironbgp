//! Counting and logging the routes that could not be installed in the kernel,
//! or removed from it (issue #651).
//!
//! The kernel, a peer's next hops and a controller's burst decide how many
//! there are: with no `CAP_NET_ADMIN`, every route. So each is counted, by
//! family and [`Failure`], in `ironbgpd_bgp_fib_failures_total`, and the lines
//! are bounded by the daemon's [`DiscardLog`]: the first at once and in full,
//! then a summary at most every [`SUMMARY_INTERVAL`]. The writer task writes
//! the summary of a run that is over, and what is left when it ends.
//!
//! What counts is what the first line would tell of: a route that starts to
//! fail, or a removal that fails. A retry that fails again for the same reason
//! is only in `ironbgpd_bgp_fib_write_failures_total`, which counts attempts.

use std::fmt::{self, Display};
use std::io;
use std::net::IpAddr;

use tokio::time::Instant;

use crate::daemon::family_gate::{DiscardLog, LogLine, SUMMARY_INTERVAL, Summary};

/// What could not be done. A closed set, which bounds the series and the log's
/// entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Failure {
    /// Another route holds the prefix at the writer's metric.
    Blocked,
    /// The kernel refused the unicast route.
    Refused,
    /// `NEXT_HOP` does not resolve.
    Unresolved,
    /// `NEXT_HOP` is this host.
    ThisHost,
    /// The null route was not installed (RFC 7999).
    Null,
    Withdraw,
    WithdrawNull,
    /// A route was not removed as the daemon stopped.
    AtShutdown,
    /// A route of the previous process was not removed at startup.
    LeftBehind,
}

impl Failure {
    /// The metric's and the lines' `reason`.
    const fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Refused => "refused",
            Self::Unresolved => "unresolved",
            Self::ThisHost => "this_host",
            Self::Null => "blackhole",
            Self::Withdraw => "withdraw",
            Self::WithdrawNull => "withdraw_blackhole",
            Self::AtShutdown => "shutdown",
            Self::LeftBehind => "left_behind",
        }
    }

    const fn describe(self) -> &'static str {
        match self {
            Self::Blocked => "not installed, though selected and advertised",
            Self::Refused => {
                "FIB install failed; the route is selected and advertised but not installed"
            }
            Self::Unresolved => "next hop does not resolve apart from this route; not installed",
            Self::ThisHost => {
                "next hop is this host itself; no route with it is installed (RFC 4271 §5.1.3)"
            }
            Self::Null => "FIB blackhole install failed",
            Self::Withdraw => "FIB withdraw failed",
            Self::WithdrawNull => "FIB blackhole withdraw failed",
            Self::AtShutdown => "kernel route not removed at shutdown",
            Self::LeftBehind => "removing a route left by a previous run failed",
        }
    }
}

/// One route's failure.
pub(super) struct Failed<'a> {
    pub(super) failure: Failure,
    pub(super) prefix: &'a dyn Display,
    pub(super) next_hop: Option<&'a dyn Display>,
    pub(super) gateway: Option<IpAddr>,
    pub(super) error: Option<&'a io::Error>,
}

/// The failures of one writer, as logged so far, by family.
#[derive(Debug, Default)]
pub(super) struct FailureLog(DiscardLog<Failure, &'static str>);

impl FailureLog {
    /// Counts and logs `failed`, a route of `afi`.
    pub(super) fn report(&mut self, afi: &'static str, failed: &Failed<'_>) {
        let Failed {
            failure,
            prefix,
            next_hop,
            gateway,
            error,
        } = *failed;
        if !uncounted() {
            crate::metrics::on_fib_failure(afi, failure.label());
        }
        let next_hop = next_hop.map(tracing::field::display);
        let gateway = gateway.map(tracing::field::display);
        let error = Because(error);
        // tokio's clock: the writer task's timers are its (TESTING.md lesson 27).
        let line = self.0.count(afi, failure, 1, Instant::now().into_std());
        match line {
            LogLine::First => tracing::warn!(
                afi,
                reason = failure.label(),
                %prefix,
                next_hop,
                gateway,
                "{}{error}; further ones are summarised at most every {}s",
                failure.describe(),
                SUMMARY_INTERVAL.as_secs()
            ),
            LogLine::Summary { prefixes, .. } => log_summary(afi, failure, prefixes),
            LogLine::Quiet => {}
        }
        // As many as there are routes: DEBUG (ADR-079).
        if line != LogLine::First {
            tracing::debug!(
                afi,
                reason = failure.label(),
                %prefix,
                next_hop,
                gateway,
                "{}{error}",
                failure.describe()
            );
        }
    }

    /// Logs the summaries that are due though nothing more has failed.
    pub(super) fn log_due(&mut self) {
        log_summaries(self.0.take_due(Instant::now().into_std()));
    }

    /// Logs every failure no line has told of: the writer ends.
    pub(super) fn log_rest(&mut self) {
        log_summaries(self.0.take_all());
    }
}

fn log_summaries(summaries: Vec<Summary<Failure, &'static str>>) {
    for s in summaries {
        log_summary(s.source, s.key, s.prefixes);
    }
}

fn log_summary(afi: &'static str, failure: Failure, routes: u64) {
    tracing::warn!(
        afi,
        reason = failure.label(),
        routes,
        "more kernel routes failed since the last line: {}",
        failure.describe()
    );
}

/// `: ` and the error, or nothing.
struct Because<'a>(Option<&'a io::Error>);

impl Display for Because<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.map_or(Ok(()), |e| write!(f, ": {e}"))
    }
}

/// `Mutant::FibFailureUncounted` (test builds only).
fn uncounted() -> bool {
    #[cfg(test)]
    return crate::daemon::mutants::active(crate::daemon::mutants::Mutant::FibFailureUncounted);
    #[cfg(not(test))]
    false
}
