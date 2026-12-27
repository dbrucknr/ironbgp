//! Counting and logging the routes a rule of the send path keeps from a peer
//! where an operator should know of it (issue #651).
//!
//! A controller's burst, a policy change or a peer's ROUTE-REFRESH decides how
//! many there are. So each is counted, by peer, family and [`Reason`], in
//! `ironbgpd_bgp_routes_not_sent_total`, and the lines are bounded by the same
//! [`DiscardLog`] as the routes refused on arrival: the first at once and in
//! full, then a summary at most every [`SUMMARY_INTERVAL`]. The heartbeat
//! writes the summary of a burst that is over ([`log_due`]). DEBUG has each
//! route.
//!
//! Counted when a verdict is applied (`outbound::apply_verdict`) or an UPDATE
//! is packed, never when one is only read, so a management query adds nothing.
//! It is a count of decisions, as in `otc_drops`: a route decided again (a
//! later change, a table walk) counts again.
//!
//! The log is the process's, as in `otc_drops`, because the outbound pipeline
//! is plain functions with no state of the daemon's to keep it in.

use std::fmt::Display;
use std::net::IpAddr;
use std::time::Instant;

use ironbgp_types::{AsPath, NextHop};

use crate::daemon::family_gate::{DiscardLog, LogLine, SUMMARY_INTERVAL, Summary};
use crate::egress::EgressBlock;

/// Why a route was not sent. A closed set, which bounds the series and the
/// log's entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Reason {
    /// [`EgressBlock::AsZero`].
    AsZero,
    /// [`EgressBlock::AsSet`].
    AsSet,
    /// RFC 4271 §5.1.3 (`NotSent::PeersOwnAddress`).
    PeersOwnAddress,
    /// `NotSent::NextHopRequired`.
    NextHopRequired,
    /// `WithheldBy::OriginatorUnknown`: not possible for an Established
    /// session's routes, so logged at ERROR.
    OriginatorUnknown,
    /// RFC 4271 §9.2: it does not fit one UPDATE toward the peer.
    TooLarge,
}

impl From<EgressBlock> for Reason {
    fn from(block: EgressBlock) -> Self {
        match block {
            EgressBlock::AsZero => Self::AsZero,
            EgressBlock::AsSet => Self::AsSet,
        }
    }
}

impl Reason {
    /// The metric's and the lines' `reason`.
    const fn label(self) -> &'static str {
        match self {
            Self::AsZero => "as_zero",
            Self::AsSet => "as_set",
            Self::PeersOwnAddress => "peers_own_address",
            Self::NextHopRequired => "next_hop_required",
            Self::OriginatorUnknown => "originator_unknown",
            Self::TooLarge => "too_large",
        }
    }

    const fn describe(self) -> &'static str {
        match self {
            Self::AsZero => EgressBlock::AsZero.describe(),
            Self::AsSet => EgressBlock::AsSet.describe(),
            Self::PeersOwnAddress => {
                "its NEXT_HOP is the peer's own address (RFC 4271 section 5.1.3) and there is \
                 no local address, other than the peer's, to use instead"
            }
            Self::NextHopRequired => {
                "it was originated with a required NEXT_HOP, and this peer would be sent \
                 another (set originated_next_hop = \"preserve\" for the peer's address family, \
                 or originate without NEXT_HOP_REQUIREMENT_EXACT)"
            }
            Self::OriginatorUnknown => {
                "it would be reflected, and the source peer's BGP Identifier is unknown"
            }
            Self::TooLarge => {
                "too large for one UPDATE, and withdrawn if the peer holds an older version \
                 (RFC 4271 §9.2)"
            }
        }
    }
}

/// Routes not sent to `peer` for one reason, and what its first line says of
/// them.
pub(crate) struct Unsent<'a> {
    pub(crate) peer: IpAddr,
    /// `ipv4` or `ipv6`.
    pub(crate) afi: &'static str,
    pub(crate) reason: Reason,
    pub(crate) routes: usize,
    /// The route, or the first of them.
    pub(crate) prefix: &'a dyn Display,
    pub(crate) detail: Detail<'a>,
}

/// What was wrong, where the reason does not say it all.
#[derive(Clone, Copy)]
pub(crate) enum Detail<'a> {
    None,
    AsPath(&'a AsPath),
    /// The next hop the peer would be sent instead.
    Instead(Option<NextHop>),
    /// The longest message the peer takes.
    MaxLen(usize),
}

type Key = (&'static str, Reason);

/// An event of every reason, at the level of the reason's lines.
macro_rules! at_level {
    ($reason:expr, $($line:tt)*) => {
        if $reason == Reason::OriginatorUnknown {
            tracing::error!($($line)*);
        } else {
            tracing::warn!($($line)*);
        }
    };
}

impl Unsent<'_> {
    /// Counts and logs these routes.
    pub(crate) fn report(&self) {
        self.report_at(Instant::now());
    }

    pub(crate) fn report_at(&self, now: Instant) {
        let Self {
            peer,
            afi,
            reason,
            routes,
            prefix,
            detail,
        } = *self;
        if !uncounted() {
            crate::metrics::on_routes_not_sent(peer, afi, reason.label(), routes);
        }
        let as_path = match detail {
            Detail::AsPath(as_path) => Some(tracing::field::display(as_path)),
            _ => None,
        };
        let instead = match detail {
            Detail::Instead(next_hop) => Some(tracing::field::debug(next_hop)),
            _ => None,
        };
        let max_len = match detail {
            Detail::MaxLen(max_len) => Some(max_len),
            _ => None,
        };
        let line = with_log(|log| log.count(peer, (afi, reason), routes, now));
        match line {
            LogLine::First => at_level!(
                reason,
                %peer,
                afi,
                reason = reason.label(),
                routes,
                %prefix,
                as_path,
                instead,
                max_len,
                "not advertising route: {}; further ones are summarised at most every {}s",
                reason.describe(),
                SUMMARY_INTERVAL.as_secs()
            ),
            LogLine::Summary { prefixes, .. } => log_summary(peer, (afi, reason), prefixes),
            LogLine::Quiet => {}
        }
        // As many as there are routes: DEBUG (ADR-079).
        if line != LogLine::First {
            tracing::debug!(
                %peer,
                afi,
                reason = reason.label(),
                routes,
                %prefix,
                as_path,
                instead,
                max_len,
                "not advertising route: {}",
                reason.describe()
            );
        }
    }
}

fn log_summary(peer: IpAddr, (afi, reason): Key, routes: u64) {
    at_level!(
        reason,
        %peer,
        afi,
        reason = reason.label(),
        routes,
        "more routes not advertised since the last line: {}",
        reason.describe()
    );
}

/// Logs the summaries due at `now` though nothing more was kept back. The
/// heartbeat calls it, without the state lock (#623).
pub(crate) fn log_due(now: Instant) {
    for Summary {
        source,
        key,
        prefixes,
        ..
    } in with_log(|log| log.take_due(now))
    {
        log_summary(source, key, prefixes);
    }
}

#[cfg(not(test))]
fn with_log<T>(f: impl FnOnce(&mut DiscardLog<Key>) -> T) -> T {
    use std::sync::{LazyLock, Mutex, PoisonError};
    static LOG: LazyLock<Mutex<DiscardLog<Key>>> = LazyLock::new(Mutex::default);
    // Each use leaves it consistent before it can panic.
    f(&mut LOG.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Tests share a process and the peers' addresses, so each has its own log.
#[cfg(test)]
fn with_log<T>(f: impl FnOnce(&mut DiscardLog<Key>) -> T) -> T {
    use std::cell::RefCell;
    thread_local! {
        static LOG: RefCell<DiscardLog<Key>> = RefCell::default();
    }
    LOG.with_borrow_mut(f)
}

/// `Mutant::UnsentUncounted` (test builds only).
fn uncounted() -> bool {
    #[cfg(test)]
    return crate::daemon::mutants::active(crate::daemon::mutants::Mutant::UnsentUncounted);
    #[cfg(not(test))]
    false
}

#[cfg(test)]
#[path = "unsent_routes_tests.rs"]
mod tests;
