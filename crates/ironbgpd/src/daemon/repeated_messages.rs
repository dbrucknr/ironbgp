//! Counting and logging messages a peer may send as often as it likes: a
//! ROUTE-REFRESH, and an End-of-RIB after its session's first (issue #651).
//!
//! RFC 2918 sets no limit on requests, and RFC 7313, which is not supported,
//! none either; RFC 4724 §2 does not say that an End-of-RIB comes once. Each
//! is counted, and the lines are bounded by the same [`DiscardLog`] as refused
//! routes: the first at once, then a summary at most every
//! [`SUMMARY_INTERVAL`], which the heartbeat writes if no more come.

use std::net::IpAddr;
use std::sync::{MutexGuard, PoisonError};
use std::time::Instant;

use ironbgp_types::AfiSafi;

use super::DaemonState;
use super::family_gate::{DiscardLog, FamilyLabel, LogLine, SUMMARY_INTERVAL, Summary};

/// The targets of the lines are those of the modules that handle the messages,
/// for `RUST_LOG` filters that name them.
const END_OF_RIB: &str = "ironbgpd::daemon::route";
const ROUTE_REFRESH: &str = "ironbgpd::daemon::route_refresh";

/// The message, and the family it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Message {
    /// A ROUTE-REFRESH that is answered.
    RouteRefresh(FamilyLabel),
    /// An End-of-RIB for a family whose End-of-RIB this session has had.
    EndOfRib(FamilyLabel),
}

impl Message {
    const fn family(self) -> &'static str {
        match self {
            Self::RouteRefresh(family) | Self::EndOfRib(family) => family.as_str(),
        }
    }
}

impl DaemonState {
    /// Counts and logs a ROUTE-REFRESH from `peer` that is being answered.
    pub(super) fn report_route_refresh(&self, peer: IpAddr, afi_safi: AfiSafi) {
        let family = FamilyLabel::of(afi_safi);
        if !uncounted() {
            crate::metrics::on_route_refresh(peer, family.as_str());
        }
        self.report_message(peer, Message::RouteRefresh(family), Instant::now());
    }

    /// Counts and logs an End-of-RIB from `peer`: `first` of its session for
    /// the family, or a repeat, which changes nothing.
    pub(super) fn report_end_of_rib(&self, peer: IpAddr, afi_safi: AfiSafi, first: bool) {
        let family = FamilyLabel::of(afi_safi);
        if !uncounted() {
            crate::metrics::on_end_of_rib_received(peer, family.as_str());
        }
        if !first {
            self.report_message(peer, Message::EndOfRib(family), Instant::now());
        } else if afi_safi == AfiSafi::IPV4_UNICAST {
            tracing::info!(target: END_OF_RIB, %peer, "received IPv4 End-of-RIB marker (RFC 4724 §2)");
        } else {
            tracing::info!(target: END_OF_RIB, %peer, "received IPv6 unicast End-of-RIB marker (RFC 4724 §2)");
        }
    }

    pub(super) fn report_message(&self, peer: IpAddr, message: Message, now: Instant) {
        let family = message.family();
        let line = self.message_log().count(peer, message, 0, now);
        match (line, message) {
            (LogLine::First, Message::RouteRefresh(_)) => tracing::info!(
                target: ROUTE_REFRESH,
                %peer,
                family,
                "re-advertising Adj-RIB-Out on ROUTE-REFRESH (RFC 2918 §4); further requests \
                 are summarised at most every {}s",
                SUMMARY_INTERVAL.as_secs()
            ),
            (LogLine::First, Message::EndOfRib(_)) => tracing::info!(
                target: END_OF_RIB,
                %peer,
                family,
                "another End-of-RIB from the peer in the same session; further ones are \
                 summarised at most every {}s",
                SUMMARY_INTERVAL.as_secs()
            ),
            (LogLine::Summary { parts, .. }, _) => log_summary(peer, message, parts),
            (LogLine::Quiet, _) => {}
        }
        // As many as the peer sends: DEBUG (ADR-079).
        if line != LogLine::First {
            match message {
                Message::RouteRefresh(_) => {
                    tracing::debug!(target: ROUTE_REFRESH, %peer, family, "answering ROUTE-REFRESH");
                }
                Message::EndOfRib(_) => {
                    tracing::debug!(target: END_OF_RIB, %peer, family, "repeated End-of-RIB");
                }
            }
        }
    }

    fn message_log(&self) -> MutexGuard<'_, DiscardLog<Message>> {
        // Each use leaves it consistent before it can panic.
        self.message_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The summaries due at `now`, for [`log_summaries`] once the state lock
    /// is released (#623).
    pub(crate) fn take_message_summaries(&self, now: Instant) -> Vec<Summary<Message>> {
        self.message_log().take_due(now)
    }
}

fn log_summary(peer: IpAddr, message: Message, count: u64) {
    let family = message.family();
    match message {
        Message::RouteRefresh(_) => tracing::info!(
            target: ROUTE_REFRESH,
            %peer,
            family,
            count,
            "more ROUTE-REFRESH requests answered since the last line"
        ),
        Message::EndOfRib(_) => tracing::info!(
            target: END_OF_RIB,
            %peer,
            family,
            count,
            "more repeated End-of-RIB markers since the last line"
        ),
    }
}

/// Logs summaries that were taken from the log before anything else came.
pub(crate) fn log_summaries(summaries: Vec<Summary<Message>>) {
    for s in summaries {
        log_summary(s.source, s.key, s.parts);
    }
}

/// `Mutant::MessageUncounted` (test builds only).
fn uncounted() -> bool {
    #[cfg(test)]
    return super::mutants::active(super::mutants::Mutant::MessageUncounted);
    #[cfg(not(test))]
    false
}
