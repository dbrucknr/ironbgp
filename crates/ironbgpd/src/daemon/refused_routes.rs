//! Announced routes that an UPDATE's own content makes unusable: counted and
//! logged (issue #651).
//!
//! The peer decides how many there are, a thousand in one UPDATE. So every
//! prefix is counted, by [`Reason`], and one UPDATE writes at most one line per
//! reason, with how many prefixes and the first few. The lines of many UPDATEs
//! are bounded by the same [`DiscardLog`] as the other discards: the first at
//! once, then a summary at most every [`SUMMARY_INTERVAL`]. The heartbeat
//! writes the summary of a flood that has stopped
//! ([`DaemonState::take_refused_summaries`]).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{MutexGuard, PoisonError};
use std::time::Instant;

use ironbgp_session::message::Prefix;
use ironbgp_types::{AsPath, NextHop, Nlri};

use super::DaemonState;
use super::family_gate::{DiscardLog, LogLine, SUMMARY_INTERVAL, Summary};
use super::ingress::IngressDrop;

/// How many of an UPDATE's prefixes its line names.
const NAMED_PREFIXES: usize = 8;

/// Why routes were refused. A closed set, so a peer cannot add series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Reason {
    /// RFC 7606 §3(d): treat-as-withdraw.
    MissingAttribute,
    /// [`IngressDrop::AsZero`].
    AsZero,
    /// [`IngressDrop::AsSet`].
    AsSet,
    /// [`IngressDrop::AsLoop`]: ordinary, so counted and not warned about.
    AsLoop,
    /// RFC 5065 §5: treat-as-withdraw (RFC 7606 §3(e)).
    ConfedAsPath,
    /// [`IngressDrop::NextHopSyntax`].
    NextHopInvalid,
    /// [`IngressDrop::NextHopOwnAddress`].
    NextHopOwnAddress,
    /// A BLACKHOLE request the session has no agreement for (RFC 7999 §3.3).
    BlackholeDenied,
}

impl Reason {
    /// The reason for `drop`; `None` for a prefix ignored for what it is, which
    /// has its own count and line (`IgnoredNlri`).
    pub(crate) const fn of(drop: IngressDrop) -> Option<Self> {
        match drop {
            IngressDrop::AsZero => Some(Self::AsZero),
            IngressDrop::AsSet => Some(Self::AsSet),
            IngressDrop::AsLoop => Some(Self::AsLoop),
            IngressDrop::NextHopSyntax => Some(Self::NextHopInvalid),
            IngressDrop::NextHopOwnAddress => Some(Self::NextHopOwnAddress),
            IngressDrop::NlriSemantic => None,
        }
    }

    /// The metric's and the lines' `reason`.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::MissingAttribute => "missing_attribute",
            Self::AsZero => "as_zero",
            Self::AsSet => "as_set",
            Self::AsLoop => "as_loop",
            Self::ConfedAsPath => "confed_as_path",
            Self::NextHopInvalid => "next_hop_invalid",
            Self::NextHopOwnAddress => "next_hop_own_address",
            Self::BlackholeDenied => "blackhole_denied",
        }
    }

    const fn describe(self) -> &'static str {
        match self {
            Self::MissingAttribute => {
                "mandatory well-known attribute missing (RFC 7606 §3(d)), treat-as-withdraw"
            }
            Self::AsZero => IngressDrop::AsZero.describe(),
            Self::AsSet => IngressDrop::AsSet.describe(),
            Self::AsLoop => IngressDrop::AsLoop.describe(),
            Self::ConfedAsPath => {
                "malformed AS_PATH (RFC 5065 §5), treat-as-withdraw (RFC 7606 §3(e))"
            }
            Self::NextHopInvalid => IngressDrop::NextHopSyntax.describe(),
            Self::NextHopOwnAddress => IngressDrop::NextHopOwnAddress.describe(),
            Self::BlackholeDenied => {
                "BLACKHOLE announcement ignored: session has no BLACKHOLE agreement, the prefix \
                 is outside `blackhole_authorized_prefixes`, or it is an RFC 9234 route leak \
                 (RFC 7999 §3.3)"
            }
        }
    }
}

/// What was wrong with the UPDATE, for its line.
#[derive(Debug, Clone)]
pub(crate) enum Cause {
    /// The type code of the attribute that is missing.
    Missing(u8),
    AsPath(AsPath),
    NextHop(NextHop),
    /// The reason says it all.
    Reason,
}

/// The routes one UPDATE had refused for one reason.
#[derive(Debug, Clone)]
pub(crate) struct Refused {
    pub(crate) reason: Reason,
    cause: Cause,
    prefixes: usize,
    first: Vec<Prefix>,
}

impl Refused {
    /// `prefixes` routes, not named.
    pub(crate) fn unnamed(reason: Reason, prefixes: usize) -> Self {
        Self {
            reason,
            cause: Cause::Reason,
            prefixes,
            first: vec![],
        }
    }

    /// Every route an UPDATE announces: those of the NLRI field and of its
    /// `MP_REACH_NLRI`s.
    pub(crate) fn whole_update(
        reason: Reason,
        cause: Cause,
        announced: &[Nlri<Ipv4Addr>],
        mp_v4: &[(Nlri<Ipv4Addr>, NextHop)],
        mp_v6: &[(Nlri<Ipv6Addr>, NextHop)],
    ) -> Self {
        let named = announced
            .iter()
            .chain(mp_v4.iter().map(|(nlri, _)| nlri))
            .map(|nlri| Prefix::V4(*nlri))
            .chain(mp_v6.iter().map(|(nlri, _)| Prefix::V6(*nlri)));
        Self {
            reason,
            cause,
            prefixes: announced.len() + mp_v4.len() + mp_v6.len(),
            first: named.take(NAMED_PREFIXES).collect(),
        }
    }

    /// Adds `prefix`, whose next hop was `next_hop`, to the entry of `refused`
    /// for `reason`.
    pub(crate) fn add_next_hop(
        refused: &mut Vec<Self>,
        reason: Reason,
        next_hop: NextHop,
        prefix: Prefix,
    ) {
        if let Some(r) = refused.iter_mut().find(|r| r.reason == reason) {
            r.prefixes += 1;
            if r.first.len() < NAMED_PREFIXES {
                r.first.push(prefix);
            }
        } else {
            refused.push(Self {
                reason,
                cause: Cause::NextHop(next_hop),
                prefixes: 1,
                first: vec![prefix],
            });
        }
    }

    /// Counts and logs these routes from `peer`.
    pub(crate) fn report(&self, log: &mut DiscardLog<Reason>, peer: IpAddr, now: Instant) {
        if !mutant(Mutant::RefusedUncounted) {
            crate::metrics::on_routes_refused(peer, self.reason.label(), self.prefixes);
        }
        let line = if self.reason == Reason::AsLoop {
            LogLine::Quiet
        } else if mutant(Mutant::RefusedUnbounded) {
            LogLine::First
        } else {
            log.count(peer, self.reason, self.prefixes, now)
        };
        match line {
            LogLine::First => tracing::warn!(
                %peer,
                reason = self.reason.label(),
                prefixes = self.prefixes,
                first_prefixes = %Named(&self.first),
                missing_attr_type = self.missing(),
                as_path = self.as_path(),
                next_hop = self.next_hop(),
                "refusing announced routes: {}; further ones are summarised at most every {}s",
                self.reason.describe(),
                SUMMARY_INTERVAL.as_secs()
            ),
            LogLine::Summary { parts, prefixes } => {
                log_summary(peer, self.reason, parts, prefixes);
            }
            LogLine::Quiet => {}
        }
        // One per UPDATE: DEBUG (ADR-079).
        if line != LogLine::First {
            tracing::debug!(
                %peer,
                reason = self.reason.label(),
                prefixes = self.prefixes,
                first_prefixes = %Named(&self.first),
                missing_attr_type = self.missing(),
                as_path = self.as_path(),
                next_hop = self.next_hop(),
                "refusing announced routes: {}",
                self.reason.describe()
            );
        }
    }

    fn missing(&self) -> Option<u8> {
        match self.cause {
            Cause::Missing(attr_type) => Some(attr_type),
            _ => None,
        }
    }

    fn as_path(&self) -> Option<tracing::field::DisplayValue<&AsPath>> {
        match &self.cause {
            Cause::AsPath(path) => Some(tracing::field::display(path)),
            _ => None,
        }
    }

    fn next_hop(&self) -> Option<tracing::field::DisplayValue<&NextHop>> {
        match &self.cause {
            Cause::NextHop(next_hop) => Some(tracing::field::display(next_hop)),
            _ => None,
        }
    }
}

fn log_summary(peer: IpAddr, reason: Reason, updates: u64, prefixes: u64) {
    tracing::warn!(
        %peer,
        reason = reason.label(),
        updates,
        prefixes,
        "more announced routes refused since the last line: {}",
        reason.describe()
    );
}

/// Logs summaries that were taken from the log before anything else came.
pub(crate) fn log_summaries(summaries: Vec<Summary<Reason>>) {
    for s in summaries {
        log_summary(s.source, s.key, s.parts, s.prefixes);
    }
}

impl DaemonState {
    pub(super) fn refused_log(&self) -> MutexGuard<'_, DiscardLog<Reason>> {
        // Each use leaves it consistent before it can panic.
        self.refused_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The summaries of refused routes due at `now`, for [`log_summaries`]
    /// once the state lock is released (#623).
    pub(crate) fn take_refused_summaries(&self, now: Instant) -> Vec<Summary<Reason>> {
        self.refused_log().take_due(now)
    }
}

/// Prefixes separated by commas, written only if the line is.
struct Named<'a>(&'a [Prefix]);

impl fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, prefix) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            match prefix {
                Prefix::V4(p) => write!(f, "{p}")?,
                Prefix::V6(p) => write!(f, "{p}")?,
            }
        }
        Ok(())
    }
}

// Negative controls: see `super::mutants`.

#[cfg(test)]
use super::mutants::{Mutant, active as mutant};

#[cfg(not(test))]
#[derive(Clone, Copy)]
enum Mutant {
    RefusedUnbounded,
    RefusedUncounted,
}

#[cfg(not(test))]
const fn mutant(_: Mutant) -> bool {
    false
}
