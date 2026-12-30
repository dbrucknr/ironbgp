//! Route lines (ADR-080): what the management API did to the originated
//! routes.
//!
//! - One DEBUG line per route originated or withdrawn, on the target
//!   [`ROUTE_LOG_TARGET`]: `route originated` with `prefix`, `next_hop` and
//!   `afi`, `route withdrawn` with `prefix` and `afi`. Off unless the filter
//!   enables that target at DEBUG; a batch then checks once and does nothing
//!   per route.
//! - One INFO summary, `originated routes changed`, at most once per
//!   [`SUMMARY_INTERVAL`] and only when something changed: how many routes were
//!   originated and withdrawn in each family since the last one, and how many
//!   are originated now. Written from the heartbeat, so its number is bounded
//!   by time, not by the table or by how the controller batches its calls.

use std::fmt::Display;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ironbgp_types::NextHop;

/// The target of the route lines.
pub(crate) const ROUTE_LOG_TARGET: &str = "ironbgpd::route";

/// The shortest time between two summaries. It sets how fresh the summary is
/// and how many lines it writes (at most 8,640 a day), nothing else: the
/// counts it reports are kept whole between summaries.
pub(crate) const SUMMARY_INTERVAL: Duration = Duration::from_secs(10);

/// Whether the per-route lines are on: checked once per call or batch.
pub(crate) fn lines_enabled() -> bool {
    tracing::enabled!(target: ROUTE_LOG_TARGET, tracing::Level::DEBUG)
}

/// The address family of `prefix`, as the `afi` field names it.
fn afi(v6: bool) -> &'static str {
    if v6 { "ipv6" } else { "ipv4" }
}

/// Logs one `route originated` line per route.
pub(crate) fn originated<P: Display>(
    v6: bool,
    routes: impl IntoIterator<Item = (P, Option<NextHop>)>,
) {
    let afi = afi(v6);
    for (prefix, next_hop) in routes {
        tracing::debug!(
            target: ROUTE_LOG_TARGET,
            %prefix,
            next_hop = next_hop.map(tracing::field::display),
            afi,
            "route originated"
        );
    }
}

/// Logs one `route withdrawn` line per prefix.
pub(crate) fn withdrawn<P: Display>(v6: bool, prefixes: impl IntoIterator<Item = P>) {
    let afi = afi(v6);
    for prefix in prefixes {
        tracing::debug!(target: ROUTE_LOG_TARGET, %prefix, afi, "route withdrawn");
    }
}

/// What has changed in the originated routes since the last summary.
#[derive(Debug)]
pub(crate) struct RouteActivity {
    originated_v4: AtomicU64,
    originated_v6: AtomicU64,
    withdrawn_v4: AtomicU64,
    withdrawn_v6: AtomicU64,
    last_summary: Mutex<Instant>,
}

impl Default for RouteActivity {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl RouteActivity {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            originated_v4: AtomicU64::new(0),
            originated_v6: AtomicU64::new(0),
            withdrawn_v4: AtomicU64::new(0),
            withdrawn_v6: AtomicU64::new(0),
            last_summary: Mutex::new(now),
        }
    }

    /// `n` routes were originated (new or replaced) in a family.
    pub(crate) fn originated(&self, v6: bool, n: usize) {
        let counter = if v6 {
            &self.originated_v6
        } else {
            &self.originated_v4
        };
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// `n` originated routes were withdrawn in a family. A prefix that was not
    /// originated is not counted.
    pub(crate) fn withdrawn(&self, v6: bool, n: usize) {
        let counter = if v6 {
            &self.withdrawn_v6
        } else {
            &self.withdrawn_v4
        };
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// The summary, if one is due at `now`: something changed, and the last
    /// summary was at least [`SUMMARY_INTERVAL`] ago. `total_v4` and
    /// `total_v6` are how many routes are originated now.
    ///
    /// The caller holds the state lock, so this does not log it: the caller
    /// does, with [`Summary::log`], once the lock is released (ADR-080, #623).
    pub(crate) fn summarize(
        &self,
        now: Instant,
        total_v4: usize,
        total_v6: usize,
    ) -> Option<Summary> {
        let mut last = self.last_summary.lock().unwrap();
        let since = now.saturating_duration_since(*last);
        if since < SUMMARY_INTERVAL {
            return None;
        }
        let originated_ipv4 = self.originated_v4.swap(0, Ordering::Relaxed);
        let originated_ipv6 = self.originated_v6.swap(0, Ordering::Relaxed);
        let withdrawn_ipv4 = self.withdrawn_v4.swap(0, Ordering::Relaxed);
        let withdrawn_ipv6 = self.withdrawn_v6.swap(0, Ordering::Relaxed);
        if originated_ipv4 + originated_ipv6 + withdrawn_ipv4 + withdrawn_ipv6 == 0 {
            return None;
        }
        *last = now;
        Some(Summary {
            originated_ipv4,
            originated_ipv6,
            withdrawn_ipv4,
            withdrawn_ipv6,
            total_ipv4: total_v4,
            total_ipv6: total_v6,
            seconds: since.as_secs(),
        })
    }
}

/// What one `originated routes changed` line says. Its changes have been taken
/// from the [`RouteActivity`]: not logging it loses them.
#[must_use]
pub(crate) struct Summary {
    originated_ipv4: u64,
    originated_ipv6: u64,
    withdrawn_ipv4: u64,
    withdrawn_ipv6: u64,
    total_ipv4: usize,
    total_ipv6: usize,
    seconds: u64,
}

impl Summary {
    pub(crate) fn log(self) {
        tracing::info!(
            target: ROUTE_LOG_TARGET,
            originated_ipv4 = self.originated_ipv4,
            originated_ipv6 = self.originated_ipv6,
            withdrawn_ipv4 = self.withdrawn_ipv4,
            withdrawn_ipv6 = self.withdrawn_ipv6,
            total_ipv4 = self.total_ipv4,
            total_ipv6 = self.total_ipv6,
            seconds = self.seconds,
            "originated routes changed"
        );
    }
}
