//! The health model: what the daemon's liveness and readiness are made of.
//!
//! No I/O and no tasks. Adapters feed facts into [`Health`] and read a
//! [`Report`] back; the failure policy is [`Task::policy`](super::Task::policy).
//!
//! | State | Meaning |
//! |---|---|
//! | failed | a task the daemon cannot run without has ended; the process exits |
//! | not ready | alive, but startup is incomplete, no BGP listener is bound, or the event loop is not making progress |
//! | degraded | ready, with a subsystem impaired; each has a stable reason code |
//!
//! Readiness says nothing about peers being Established, or about any
//! management client having replayed the routes it originates.

use std::{
    collections::{BTreeMap, BTreeSet},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::Serialize;
use tokio::time::Instant;

/// How often an idle event loop records that it is still running.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// The event loop is unresponsive after this long without progress.
///
/// Far above the one to two seconds a full-table teardown holds the loop
/// (`PRODUCTION_READINESS.md` PR-1), so heavy but healthy work does not flap
/// readiness.
pub(crate) const EVENT_LOOP_STALL_AFTER: Duration = Duration::from_secs(10);

/// One of the two BGP listening sockets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ListenerFamily {
    Ipv4,
    Ipv6,
}

/// A way the daemon can be ready but impaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Degradation {
    BgpListenerDown(ListenerFamily),
    RpkiCacheDisconnected,
    RpkiClientStopped,
    RpkiReevaluationStopped,
    KernelFibUnavailable,
    KernelFibTrackingUnavailable,
    MetricsExporterDown,
    PeerSessionTaskDead,
}

impl Degradation {
    /// Every degradation, so that each has a metric series from the start.
    pub(crate) const ALL: [Self; 9] = [
        Self::BgpListenerDown(ListenerFamily::Ipv4),
        Self::BgpListenerDown(ListenerFamily::Ipv6),
        Self::RpkiCacheDisconnected,
        Self::RpkiClientStopped,
        Self::RpkiReevaluationStopped,
        Self::KernelFibUnavailable,
        Self::KernelFibTrackingUnavailable,
        Self::MetricsExporterDown,
        Self::PeerSessionTaskDead,
    ];

    /// The stable, machine-readable reason code.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::BgpListenerDown(ListenerFamily::Ipv4) => "bgp_listener_ipv4_down",
            Self::BgpListenerDown(ListenerFamily::Ipv6) => "bgp_listener_ipv6_down",
            Self::RpkiCacheDisconnected => "rpki_cache_disconnected",
            Self::RpkiClientStopped => "rpki_client_stopped",
            Self::RpkiReevaluationStopped => "rpki_reevaluation_stopped",
            Self::KernelFibUnavailable => "kernel_fib_unavailable",
            Self::KernelFibTrackingUnavailable => "kernel_fib_tracking_unavailable",
            Self::MetricsExporterDown => "metrics_exporter_down",
            Self::PeerSessionTaskDead => "peer_session_task_dead",
        }
    }
}

/// The event loop's sign of life.
#[derive(Debug, Clone, Default)]
pub(crate) struct Heartbeat(Arc<Mutex<Option<Instant>>>);

impl Heartbeat {
    pub(crate) fn beat(&self) {
        *lock(&self.0) = Some(Instant::now());
    }

    /// Time since the last beat, or `None` before the first.
    fn age(&self) -> Option<Duration> {
        lock(&self.0).map(|at| at.elapsed())
    }
}

/// A live condition, asked at report time: `Some(detail)` while it holds.
type Probe = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Default)]
struct Inner {
    started: bool,
    listeners: BTreeSet<ListenerFamily>,
    failed: BTreeMap<&'static str, String>,
    degraded: BTreeMap<Degradation, String>,
    probes: Vec<(Degradation, Probe)>,
}

/// The shared health record.
///
/// Reading it never touches the daemon's routing state or its lock, so a
/// stalled daemon still answers.
#[derive(Clone, Default)]
pub(crate) struct Health {
    inner: Arc<Mutex<Inner>>,
    heartbeat: Heartbeat,
}

impl Health {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The event loop's end of the responsiveness check.
    pub(crate) fn heartbeat(&self) -> Heartbeat {
        self.heartbeat.clone()
    }

    /// Everything has been started; what is not ready now is a fault.
    pub(crate) fn startup_complete(&self) {
        lock(&self.inner).started = true;
    }

    pub(crate) fn listener_bound(&self, family: ListenerFamily) {
        lock(&self.inner).listeners.insert(family);
    }

    /// Records a lasting degradation. The first detail recorded is kept.
    pub(crate) fn degrade(&self, degradation: Degradation, detail: impl Into<String>) {
        let mut inner = lock(&self.inner);
        if let Degradation::BgpListenerDown(family) = degradation {
            inner.listeners.remove(&family);
        }
        inner
            .degraded
            .entry(degradation)
            .or_insert_with(|| detail.into());
    }

    /// Records the loss of something the daemon cannot run without.
    pub(super) fn fail(&self, code: &'static str, detail: impl Into<String>) {
        lock(&self.inner).failed.insert(code, detail.into());
    }

    /// Adds a condition that is checked each time a report is made. It must
    /// not block.
    pub(crate) fn probe(
        &self,
        degradation: Degradation,
        probe: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) {
        lock(&self.inner)
            .probes
            .push((degradation, Arc::new(probe)));
    }

    pub(crate) fn report(&self) -> Report {
        let (started, listening, failed, mut degraded, probes) = {
            let inner = lock(&self.inner);
            (
                inner.started,
                !inner.listeners.is_empty(),
                inner.failed.clone(),
                inner.degraded.clone(),
                inner.probes.clone(),
            )
        };
        for (degradation, probe) in probes {
            // A probe that panics reads state its owner left broken.
            let answer = catch_unwind(AssertUnwindSafe(|| probe()))
                .unwrap_or_else(|_| Some("status check panicked".to_string()));
            if let Some(detail) = answer {
                degraded.entry(degradation).or_insert(detail);
            }
        }

        let mut not_ready = Vec::new();
        match self.heartbeat.age() {
            Some(age) if started => {
                if !listening {
                    not_ready.push(Reason::new("no_bgp_listener", None));
                }
                if age > EVENT_LOOP_STALL_AFTER {
                    not_ready.push(Reason::new(
                        "event_loop_unresponsive",
                        Some(format!("no progress for {}s", age.as_secs())),
                    ));
                }
            }
            _ => not_ready.push(Reason::new("starting", None)),
        }

        let failed: Vec<Reason> = failed
            .into_iter()
            .map(|(code, detail)| Reason::new(code, Some(detail)))
            .collect();
        let degraded: Vec<Reason> = degraded
            .into_iter()
            .map(|(degradation, detail)| Reason::new(degradation.code(), Some(detail)))
            .collect();

        let live = failed.is_empty();
        let ready = live && not_ready.is_empty();
        let status = if !live {
            Status::Failed
        } else if !ready {
            Status::NotReady
        } else if degraded.is_empty() {
            Status::Ok
        } else {
            Status::Degraded
        };
        Report {
            status,
            live,
            ready,
            failed,
            not_ready,
            degraded,
        }
    }
}

/// A poisoned lock still holds valid data here: every update is one
/// assignment or insertion.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Ok,
    Degraded,
    NotReady,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Reason {
    pub(crate) reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

impl Reason {
    fn new(reason: &'static str, detail: Option<String>) -> Self {
        Self { reason, detail }
    }
}

/// The daemon's health at one instant; the body of `/livez` and `/readyz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Report {
    pub(crate) status: Status,
    pub(crate) live: bool,
    pub(crate) ready: bool,
    pub(crate) failed: Vec<Reason>,
    pub(crate) not_ready: Vec<Reason>,
    pub(crate) degraded: Vec<Reason>,
}

impl Report {
    #[cfg(test)]
    pub(crate) fn degraded_codes(&self) -> Vec<&'static str> {
        self.degraded.iter().map(|r| r.reason).collect()
    }

    #[cfg(test)]
    pub(crate) fn not_ready_codes(&self) -> Vec<&'static str> {
        self.not_ready.iter().map(|r| r.reason).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// Startup done, one listener bound, the event loop beating.
    fn ready() -> Health {
        let health = Health::new();
        health.listener_bound(ListenerFamily::Ipv4);
        health.heartbeat().beat();
        health.startup_complete();
        health
    }

    #[test]
    fn starting_is_alive_and_not_ready() {
        let report = Health::new().report();
        assert!(report.live);
        assert!(!report.ready);
        assert_eq!(report.status, Status::NotReady);
        assert_eq!(report.not_ready_codes(), ["starting"]);
    }

    #[test]
    fn startup_is_incomplete_until_the_event_loop_has_run() {
        let health = Health::new();
        health.listener_bound(ListenerFamily::Ipv4);
        health.startup_complete();
        assert_eq!(health.report().not_ready_codes(), ["starting"]);
        health.heartbeat().beat();
        assert!(health.report().ready);
    }

    #[test]
    fn one_listener_down_is_degraded_and_ready() {
        let health = ready();
        health.listener_bound(ListenerFamily::Ipv6);
        health.degrade(Degradation::BgpListenerDown(ListenerFamily::Ipv4), "in use");
        let report = health.report();
        assert!(report.ready);
        assert_eq!(report.status, Status::Degraded);
        assert_eq!(report.degraded_codes(), ["bgp_listener_ipv4_down"]);
    }

    #[test]
    fn no_listener_is_alive_and_not_ready() {
        let health = ready();
        health.degrade(Degradation::BgpListenerDown(ListenerFamily::Ipv4), "gone");
        let report = health.report();
        assert!(report.live);
        assert!(!report.ready);
        assert_eq!(report.not_ready_codes(), ["no_bgp_listener"]);
    }

    #[test]
    fn failure_is_neither_live_nor_ready() {
        let health = ready();
        health.fail("fib_writer_stopped", "panicked");
        let report = health.report();
        assert!(!report.live);
        assert!(!report.ready);
        assert_eq!(report.status, Status::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_event_loop_is_not_ready_but_alive() {
        let health = ready();
        tokio::time::advance(EVENT_LOOP_STALL_AFTER).await;
        assert!(health.report().ready, "at the limit, not past it");

        tokio::time::advance(Duration::from_secs(1)).await;
        let report = health.report();
        assert!(report.live, "a stall is not a loss");
        assert_eq!(report.not_ready_codes(), ["event_loop_unresponsive"]);

        health.heartbeat().beat();
        assert!(health.report().ready, "recovers when the loop does");
    }

    #[test]
    fn a_probe_degrades_only_while_its_condition_holds() {
        let health = ready();
        let down = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&down);
        health.probe(Degradation::RpkiCacheDisconnected, move || {
            seen.load(Ordering::SeqCst).then(|| "lost".to_string())
        });
        assert_eq!(health.report().status, Status::Ok);
        down.store(true, Ordering::SeqCst);
        assert_eq!(
            health.report().degraded_codes(),
            ["rpki_cache_disconnected"]
        );
        down.store(false, Ordering::SeqCst);
        assert_eq!(health.report().status, Status::Ok);
    }

    #[test]
    fn a_panicking_probe_is_reported_as_degraded() {
        let health = ready();
        health.probe(Degradation::RpkiCacheDisconnected, || panic!("poisoned"));
        assert_eq!(
            health.report().degraded_codes(),
            ["rpki_cache_disconnected"]
        );
    }

    #[test]
    fn every_degradation_has_its_own_code() {
        let codes: BTreeSet<_> = Degradation::ALL.iter().map(|d| d.code()).collect();
        assert_eq!(codes.len(), Degradation::ALL.len());
    }

    #[test]
    fn the_report_serializes_with_stable_field_names() {
        let health = ready();
        health.degrade(Degradation::MetricsExporterDown, "bind failed");
        assert_eq!(
            serde_json::to_string(&health.report()).unwrap(),
            r#"{"status":"degraded","live":true,"ready":true,"failed":[],"not_ready":[],"degraded":[{"reason":"metrics_exporter_down","detail":"bind failed"}]}"#
        );
    }
}
