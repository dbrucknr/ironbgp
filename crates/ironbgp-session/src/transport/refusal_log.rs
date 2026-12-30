//! Counting and logging the connections from a configured peer that are
//! refused, or that are accepted without the TCP MD5 authentication configured
//! for them (issue #651).
//!
//! No timer bounds how often a host connects: a session's `IdleHoldTime` paces
//! only the connections it uses itself, not a second one beside it, and the
//! listener has no such timer. So each event is counted, and its lines are
//! within a [`LineBudget`] for each peer: at WARN while the budget lasts, then
//! at DEBUG, with a summary at WARN.
//!
//! Only a configured peer gets here. A connection from any other address is
//! closed by the caller of the listener, which logs it at DEBUG.

use std::collections::HashMap;
use std::net::IpAddr;

use tokio::time::Instant;

use super::line_budget::LineBudget;

/// Refused connections, by `peer` and `reason` ([`Refusal::reason`]).
const REFUSED: &str = "ironbgp_session_connections_refused_total";
/// Inbound connections accepted without the configured TCP MD5, by `peer`.
const UNAUTHENTICATED: &str = "ironbgp_session_unauthenticated_connections_total";

/// Logs at WARN if `$in_full`, otherwise at DEBUG.
macro_rules! warn_or_debug {
    ($in_full:expr, $($line:tt)*) => {
        if $in_full {
            tracing::warn!($($line)*);
        } else {
            tracing::debug!($($line)*);
        }
    };
}
pub(crate) use warn_or_debug;

/// Why a connection did not become, or replace, the session's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The listener could not vouch for the peer's TCP MD5 key.
    Md5,
    /// The session's TTL could not be set on it.
    Ttl,
    /// The session is Established and the new connection may not replace it
    /// (RFC 4271 §6.8).
    AlreadyEstablished,
    /// A collision candidate's first message was not an acceptable OPEN.
    Open,
    /// A collision candidate sent no OPEN in time.
    OpenTimeout,
    /// The peer closed a collision candidate with a NOTIFICATION.
    PeerNotification,
    /// A collision candidate that lost to the session's connection (RFC 4271
    /// §6.8), or was in no collision with it.
    Collision,
}

impl Refusal {
    /// The metric's `reason`: a closed set, so a peer cannot add series.
    const fn reason(self) -> &'static str {
        match self {
            Self::Md5 => "tcp_md5",
            Self::Ttl => "ttl",
            Self::AlreadyEstablished => "already_established",
            Self::Open => "open",
            Self::OpenTimeout => "open_timeout",
            Self::PeerNotification => "peer_notification",
            Self::Collision => "collision",
        }
    }
}

fn count_refusal(peer: IpAddr, refusal: Refusal) {
    if crate::mutants::active(crate::mutants::Mutant::RefusalUncounted) {
        return;
    }
    metrics::counter!(REFUSED, "peer" => peer.to_string(), "reason" => refusal.reason())
        .increment(1);
}

/// The connections one session has refused. It outlives the session's
/// connections, so a peer gets no new lines by reconnecting.
#[derive(Debug, Default)]
pub(super) struct RefusalLog(LineBudget<Refusal>);

impl RefusalLog {
    /// Whether the lines of a refusal at `now` would be logged in full.
    pub(super) fn has_room(&self, now: Instant) -> bool {
        self.0.has_room(now)
    }

    /// Counts `refusal`, and returns whether its lines are logged in full.
    #[must_use]
    pub(super) fn record(&mut self, peer: IpAddr, refusal: Refusal, now: Instant) -> bool {
        count_refusal(peer, refusal);
        self.0.record(now, refusal)
    }

    /// When [`Self::summarise`] is to be called, if there is anything to
    /// summarise.
    pub(super) fn summary_due(&self) -> Option<Instant> {
        self.0.summary_due()
    }

    /// Logs the summary of the refusals not logged in full since the last one,
    /// if there are any.
    pub(super) fn summarise(&mut self, peer: IpAddr, now: Instant) {
        if let Some(unlogged) = self.0.take_summary() {
            tracing::warn!(
                %peer,
                count = unlogged.count,
                seconds = unlogged.seconds(now),
                last_reason = unlogged.latest.reason(),
                "more connections from the peer refused, not logged one by one; \
                 {REFUSED} counts them by reason"
            );
        }
    }
}

/// What a listener has done with the connections of peers that have a TCP MD5
/// key. Its size is bounded by the peers that were configured with one.
#[derive(Debug, Default)]
pub(super) struct ListenerLog(HashMap<IpAddr, LineBudget<&'static str>>);

impl ListenerLog {
    /// Counts a connection from `peer` that was refused, and returns whether
    /// it is logged in full.
    #[must_use]
    pub(super) fn refused(&mut self, peer: IpAddr, now: Instant) -> bool {
        count_refusal(peer, Refusal::Md5);
        self.record(peer, "refused", now)
    }

    /// Counts a connection from `peer` that was accepted without the TCP MD5
    /// configured for it, and returns whether it is logged in full.
    #[must_use]
    pub(super) fn unauthenticated(&mut self, peer: IpAddr, now: Instant) -> bool {
        if !crate::mutants::active(crate::mutants::Mutant::RefusalUncounted) {
            metrics::counter!(UNAUTHENTICATED, "peer" => peer.to_string()).increment(1);
        }
        self.record(peer, "accepted without TCP MD5", now)
    }

    fn record(&mut self, peer: IpAddr, outcome: &'static str, now: Instant) -> bool {
        if !self.0.contains_key(&peer) {
            // Peers that are gone, or quiet.
            self.0.retain(|_, budget| !budget.is_spent(now));
        }
        self.0.entry(peer).or_default().record(now, outcome)
    }

    /// When [`Self::summarise`] is to be called, if there is anything to
    /// summarise.
    pub(super) fn summary_due(&self) -> Option<Instant> {
        self.0.values().filter_map(LineBudget::summary_due).min()
    }

    /// Logs the summaries due by `due`; all there are if it is `None`.
    pub(super) fn summarise(&mut self, due: Option<Instant>) {
        let now = Instant::now();
        for (peer, budget) in &mut self.0 {
            if due.is_some_and(|due| budget.summary_due().is_none_or(|at| at > due)) {
                continue;
            }
            if let Some(unlogged) = budget.take_summary() {
                tracing::warn!(
                    %peer,
                    count = unlogged.count,
                    seconds = unlogged.seconds(now),
                    last_outcome = unlogged.latest,
                    "more inbound BGP connections refused or accepted without TCP MD5, not \
                     logged one by one; {REFUSED} and {UNAUTHENTICATED} count them"
                );
            }
        }
    }
}
