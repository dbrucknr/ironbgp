//! The health model: what the daemon's liveness and readiness are made of.
//!
//! No I/O and no tasks. Adapters feed facts into [`Health`] and read a
//! [`Report`] back; the failure policy is [`Task::policy`](super::Task::policy).
//!
//! | State | Meaning |
//! |---|---|
//! | failed | startup could not complete, or a required task has ended; the process exits |
//! | not ready | alive, but startup is incomplete, the event loop is not making progress, or a required subsystem's backend is failing |
//! | degraded | ready, with something optional impaired |
//!
//! Every reason has a stable code. What is required follows from the
//! configuration ([`Requirements`]). Being ready says nothing about peers being
//! Established (one that stays down is a degradation), or about any management client having replayed the routes it
//! originates.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::Serialize;
use tokio::time::Instant;

use super::{FailurePolicy, Task};
use crate::daemon::peer_conditions::PeerCondition;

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

impl ListenerFamily {
    /// The family of a listener bound to `ip`.
    pub(crate) const fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => Self::Ipv4,
            IpAddr::V6(_) => Self::Ipv6,
        }
    }

    /// The `afi` label of its metrics.
    pub(crate) const fn afi(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
        }
    }
}

/// Whether the deployment needs a subsystem in order to be ready.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Need {
    /// Its failure is reported as degraded; the daemon stays ready.
    #[default]
    Optional,
    /// While it fails the daemon is not ready, and losing its task is fatal.
    Required,
}

/// The subsystems whose need follows from the configuration. The event loop,
/// command processor, management server, health listener and at least one BGP
/// listener are always required; the metrics exporter never is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Requirements {
    /// Required with `[daemon] fib_required = true`.
    pub(crate) fib: Need,
    /// Required with `[daemon.rpki] reject_invalid = true` or
    /// `reject_invalid_on_export = true`.
    pub(crate) rpki: Need,
}

/// Something wrong that does not by itself end the process. Reported under
/// `not_ready` when it is an unmet requirement and `degraded` otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Condition {
    BgpListenerDown(ListenerFamily),
    RpkiCacheDisconnected,
    RpkiDataUnavailable,
    RpkiClientStopped,
    RpkiReevaluationStopped,
    KernelFibUnavailable,
    KernelFibTrackingUnavailable,
    KernelFibRoutesNotApplied,
    KernelFibJournalUnwritable,
    MetricsExporterDown,
    PeerSessionTaskDead,
    /// `forwarding_state_after_restart` is on but its record cannot be
    /// written, so every restart clears the Forwarding State bit (ADR-027).
    PlannedRestartRecordUnwritable,
    /// A planned-restart record exists and could not be removed: this start
    /// cleared the Forwarding State bit (ADR-027).
    PlannedRestartRecordStuck,
    /// The planned-restart record path is a symlink or another non-file: not
    /// a record, left untouched; this start cleared the F bit (ADR-027).
    PlannedRestartRecordNotAFile,
    /// The record was removed but its directory could not be flushed: this
    /// start cleared the F bit (ADR-027).
    PlannedRestartRecordNotDurable,
    /// The replay timeout started the BGP sessions and `CompleteReplay` has
    /// not come since: End-of-RIB is withheld (ADR-062).
    ReplayIncomplete,
    /// The restart marker could not be read, created or flushed: this start
    /// cannot tell a restart from a first start, and clears the R bit as a
    /// fallback (#531).
    RestartDetectionUnavailable,
    /// A family has originated at least `originated_routes_warn_percent` of
    /// its limit: new routes will soon be refused (ADR-093).
    OriginatedRoutesNearLimit,
    /// The task that keeps a BMP station connected ended: that station gets
    /// nothing until the daemon restarts (ADR-121). A station that can't be
    /// reached is not this.
    BmpStationTaskDead,
    /// A configured peer has had no session for `[daemon] peer_down_after`
    /// (ADR-124).
    PeerDown,
    /// A peer's sessions keep ending (ADR-124).
    PeerFlapping,
    /// A peer acknowledges nothing it is sent (ADR-125).
    PeerNotTakingUpdates,
    /// Single or urgent changes are not handed to a peer's session (ADR-126).
    PeerUrgentChangesWaiting,
}

impl Condition {
    /// Every condition, so that each has a metric series from the start.
    pub(crate) const ALL: [Self; 24] = [
        Self::BgpListenerDown(ListenerFamily::Ipv4),
        Self::BgpListenerDown(ListenerFamily::Ipv6),
        Self::RpkiCacheDisconnected,
        Self::RpkiDataUnavailable,
        Self::RpkiClientStopped,
        Self::RpkiReevaluationStopped,
        Self::KernelFibUnavailable,
        Self::KernelFibTrackingUnavailable,
        Self::KernelFibRoutesNotApplied,
        Self::KernelFibJournalUnwritable,
        Self::MetricsExporterDown,
        Self::PeerSessionTaskDead,
        Self::PlannedRestartRecordUnwritable,
        Self::PlannedRestartRecordStuck,
        Self::PlannedRestartRecordNotAFile,
        Self::PlannedRestartRecordNotDurable,
        Self::ReplayIncomplete,
        Self::RestartDetectionUnavailable,
        Self::OriginatedRoutesNearLimit,
        Self::BmpStationTaskDead,
        Self::PeerDown,
        Self::PeerFlapping,
        Self::PeerNotTakingUpdates,
        Self::PeerUrgentChangesWaiting,
    ];

    /// The stable, machine-readable reason code.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::BgpListenerDown(ListenerFamily::Ipv4) => "bgp_listener_ipv4_down",
            Self::BgpListenerDown(ListenerFamily::Ipv6) => "bgp_listener_ipv6_down",
            Self::RpkiCacheDisconnected => "rpki_cache_disconnected",
            Self::RpkiDataUnavailable => "rpki_data_unavailable",
            Self::RpkiClientStopped => "rpki_client_stopped",
            Self::RpkiReevaluationStopped => "rpki_reevaluation_stopped",
            Self::KernelFibUnavailable => "kernel_fib_unavailable",
            Self::KernelFibTrackingUnavailable => "kernel_fib_tracking_unavailable",
            Self::KernelFibRoutesNotApplied => "kernel_fib_routes_not_applied",
            Self::KernelFibJournalUnwritable => "kernel_fib_journal_unwritable",
            Self::MetricsExporterDown => "metrics_exporter_down",
            Self::PeerSessionTaskDead => "peer_session_task_dead",
            Self::PlannedRestartRecordUnwritable => "planned_restart_record_unwritable",
            Self::PlannedRestartRecordStuck => "planned_restart_record_stuck",
            Self::PlannedRestartRecordNotAFile => "planned_restart_record_not_a_file",
            Self::PlannedRestartRecordNotDurable => "planned_restart_record_not_durable",
            Self::ReplayIncomplete => "replay_incomplete",
            Self::RestartDetectionUnavailable => "restart_detection_unavailable",
            Self::OriginatedRoutesNearLimit => "originated_routes_near_limit",
            Self::BmpStationTaskDead => "bmp_station_task_dead",
            Self::PeerDown => PeerCondition::Down.code(),
            Self::PeerFlapping => PeerCondition::Flapping.code(),
            Self::PeerNotTakingUpdates => PeerCondition::NotTakingUpdates.code(),
            Self::PeerUrgentChangesWaiting => PeerCondition::UrgentChangesWaiting.code(),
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
    pub(crate) fn age(&self) -> Option<Duration> {
        lock(&self.0).map(|at| at.elapsed())
    }
}

/// A live condition, asked at report time: `Some(detail)` while it holds.
type Probe = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Default)]
struct Inner {
    started: bool,
    /// A requested stop is under way.
    stopping: bool,
    requirements: Requirements,
    /// The families whose listener task is running.
    listeners: BTreeSet<ListenerFamily>,
    /// Those of `listeners` that have no socket now, and why: the task is
    /// trying to bind one again (#312).
    unbound: BTreeMap<ListenerFamily, String>,
    failed: BTreeMap<&'static str, String>,
    degraded: BTreeMap<Condition, String>,
    probes: Vec<(Condition, Need, Probe)>,
    /// Lets tests end any watched task of a running daemon.
    #[cfg(test)]
    watched: Vec<(Task, tokio::task::AbortHandle)>,
    /// Lets tests hold the state lock of a running daemon.
    #[cfg(test)]
    state: Option<Arc<tokio::sync::RwLock<crate::DaemonState>>>,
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

    /// Sets what the configuration requires. Before any task is watched.
    pub(crate) fn require(&self, requirements: Requirements) {
        lock(&self.inner).requirements = requirements;
    }

    /// The event loop's end of the responsiveness check.
    pub(crate) fn heartbeat(&self) -> Heartbeat {
        self.heartbeat.clone()
    }

    /// Everything has been started; what is not ready now is a fault.
    pub(crate) fn startup_complete(&self) {
        lock(&self.inner).started = true;
    }

    /// A stop has been requested. The process is alive but is not to be sent
    /// traffic or routes: it is not ready.
    pub(crate) fn stopping(&self) {
        lock(&self.inner).stopping = true;
    }

    pub(crate) fn listener_bound(&self, family: ListenerFamily) {
        lock(&self.inner).listeners.insert(family);
    }

    /// `family`'s listener lost its socket and could not bind another. Its task
    /// keeps trying, so this holds only until [`listener_rebound`](Self::listener_rebound).
    /// Degraded while the other listener accepts; with none accepting, the one
    /// listener that is required is missing and the daemon is not ready.
    pub(crate) fn listener_unbound(&self, family: ListenerFamily, detail: String) {
        lock(&self.inner).unbound.insert(family, detail);
    }

    /// `family`'s listener has a socket again.
    pub(crate) fn listener_rebound(&self, family: ListenerFamily) {
        lock(&self.inner).unbound.remove(&family);
    }

    /// Records a lasting degradation. The first detail recorded is kept.
    pub(crate) fn degrade(&self, condition: Condition, detail: impl Into<String>) {
        lock(&self.inner)
            .degraded
            .entry(condition)
            .or_insert_with(|| detail.into());
    }

    /// Records why the process is about to exit.
    pub(super) fn fail(&self, code: &'static str, detail: impl Into<String>) {
        lock(&self.inner).failed.insert(code, detail.into());
    }

    /// Applies `task`'s failure policy, as one step so that two listeners
    /// lost at once cannot each count on the other.
    pub(super) fn lose(&self, task: Task, detail: &str) -> FailurePolicy {
        let mut inner = lock(&self.inner);
        if let Task::BgpListener(family) = task {
            inner.listeners.remove(&family);
            inner.unbound.remove(&family);
        }
        let policy = task.policy(inner.requirements, !inner.listeners.is_empty());
        match policy {
            FailurePolicy::Exit(code) => {
                inner.failed.insert(code, detail.to_string());
            }
            FailurePolicy::Degrade(condition) => {
                inner
                    .degraded
                    .entry(condition)
                    .or_insert_with(|| detail.to_string());
            }
        }
        policy
    }

    /// Adds a condition that is checked each time a report is made. It must
    /// not block.
    pub(crate) fn probe(
        &self,
        condition: Condition,
        need: Need,
        probe: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) {
        lock(&self.inner)
            .probes
            .push((condition, need, Arc::new(probe)));
    }

    #[cfg(test)]
    pub(super) fn record_watched(&self, task: Task, abort: tokio::task::AbortHandle) {
        lock(&self.inner).watched.push((task, abort));
    }

    #[cfg(test)]
    pub(crate) fn record_state(&self, state: &Arc<tokio::sync::RwLock<crate::DaemonState>>) {
        lock(&self.inner).state = Some(Arc::clone(state));
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> Arc<tokio::sync::RwLock<crate::DaemonState>> {
        lock(&self.inner).state.clone().expect("a started daemon")
    }

    #[cfg(test)]
    pub(crate) fn watched(&self) -> Vec<Task> {
        lock(&self.inner).watched.iter().map(|(t, _)| *t).collect()
    }

    /// Ends the watched task, as an unexpected cancellation would.
    #[cfg(test)]
    pub(crate) fn abort(&self, task: Task) {
        let inner = lock(&self.inner);
        let (_, abort) = inner
            .watched
            .iter()
            .find(|(t, _)| *t == task)
            .unwrap_or_else(|| panic!("{task:?} is not watched"));
        abort.abort();
    }

    pub(crate) fn report(&self) -> Report {
        let mut unmet = BTreeMap::new();
        let (started, stopping, failed, mut degraded, probes) = {
            let inner = lock(&self.inner);
            let mut degraded = inner.degraded.clone();
            let accepting = inner.listeners.len() > inner.unbound.len();
            let unbound = if accepting { &mut degraded } else { &mut unmet };
            for (family, detail) in &inner.unbound {
                unbound.insert(Condition::BgpListenerDown(*family), detail.clone());
            }
            (
                inner.started,
                inner.stopping,
                inner.failed.clone(),
                degraded,
                inner.probes.clone(),
            )
        };
        for (condition, need, probe) in probes {
            // A probe that panics reads state its owner left broken.
            let answer = catch_unwind(AssertUnwindSafe(|| probe()))
                .unwrap_or_else(|_| Some("status check panicked".to_string()));
            let Some(detail) = answer else { continue };
            match need {
                Need::Required => unmet.entry(condition).or_insert(detail),
                Need::Optional => degraded.entry(condition).or_insert(detail),
            };
        }

        let mut not_ready = Vec::new();
        match self.heartbeat.age() {
            Some(age) if started => {
                if age > EVENT_LOOP_STALL_AFTER {
                    not_ready.push(Reason::new(
                        "event_loop_unresponsive",
                        Some(format!("no progress for {}s", age.as_secs())),
                    ));
                }
            }
            _ => not_ready.push(Reason::new("starting", None)),
        }
        not_ready.extend(reasons(unmet));
        if stopping {
            not_ready.push(Reason::new("shutting_down", None));
        }

        let failed: Vec<Reason> = failed
            .into_iter()
            .map(|(code, detail)| Reason::new(code, Some(detail)))
            .collect();
        let degraded: Vec<Reason> = reasons(degraded).collect();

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

fn reasons(conditions: BTreeMap<Condition, String>) -> impl Iterator<Item = Reason> {
    conditions
        .into_iter()
        .map(|(condition, detail)| Reason::new(condition.code(), Some(detail)))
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

    /// Issue #233: a daemon being stopped is still alive, so it is not
    /// restarted for failing a liveness probe, but takes no new traffic.
    #[test]
    fn a_requested_stop_is_live_and_not_ready() {
        let health = ready();
        health.stopping();
        let report = health.report();
        assert!(report.live);
        assert!(!report.ready);
        assert_eq!(report.status, Status::NotReady);
        assert_eq!(report.not_ready_codes(), ["shutting_down"]);
    }

    /// Issue #312, and `ARCHITECTURE.md`, "What is required": at least one BGP
    /// listener. One of two without a socket is degraded, none left with one
    /// is not ready, and either passes when the socket is back.
    #[test]
    fn a_listener_without_a_socket_is_degraded_and_none_with_one_is_not_ready() {
        use ListenerFamily::{Ipv4, Ipv6};
        let health = ready();
        health.listener_bound(Ipv6);

        health.listener_unbound(Ipv6, "in use".into());
        let report = health.report();
        assert_eq!(report.status, Status::Degraded);
        assert!(report.ready);
        assert_eq!(report.degraded_codes(), ["bgp_listener_ipv6_down"]);

        health.listener_unbound(Ipv4, "in use".into());
        let report = health.report();
        assert!(report.live, "it is retried, and sessions stay up");
        assert_eq!(report.status, Status::NotReady);
        assert_eq!(
            report.not_ready_codes(),
            ["bgp_listener_ipv4_down", "bgp_listener_ipv6_down"]
        );
        assert!(report.degraded.is_empty());

        health.listener_rebound(Ipv6);
        assert_eq!(health.report().degraded_codes(), ["bgp_listener_ipv4_down"]);
        health.listener_rebound(Ipv4);
        assert_eq!(health.report().status, Status::Ok);
    }

    /// A family that never had a listener does not count as one that accepts.
    #[test]
    fn the_only_listener_without_a_socket_is_not_ready() {
        let health = ready();
        health.degrade(
            Condition::BgpListenerDown(ListenerFamily::Ipv6),
            "no IPv6 at startup",
        );
        health.listener_unbound(ListenerFamily::Ipv4, "in use".into());
        let report = health.report();
        assert_eq!(report.not_ready_codes(), ["bgp_listener_ipv4_down"]);
        assert_eq!(report.degraded_codes(), ["bgp_listener_ipv6_down"]);
    }

    /// The task that was retrying ends: the lasting loss takes over, and is
    /// reported once.
    #[test]
    fn losing_the_task_of_a_listener_without_a_socket_is_reported_once() {
        let health = ready();
        health.listener_bound(ListenerFamily::Ipv6);
        health.listener_unbound(ListenerFamily::Ipv6, "in use".into());
        let policy = health.lose(Task::BgpListener(ListenerFamily::Ipv6), "panicked");
        assert!(matches!(policy, FailurePolicy::Degrade(_)));
        let report = health.report();
        assert!(report.ready, "the IPv4 listener accepts: {report:?}");
        assert_eq!(report.degraded.len(), 1);
        assert_eq!(report.degraded[0].detail.as_deref(), Some("panicked"));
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
    fn an_optional_condition_degrades_only_while_it_holds() {
        let health = ready();
        let down = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&down);
        health.probe(
            Condition::RpkiCacheDisconnected,
            Need::Optional,
            move || seen.load(Ordering::SeqCst).then(|| "lost".to_string()),
        );
        assert_eq!(health.report().status, Status::Ok);
        down.store(true, Ordering::SeqCst);
        let report = health.report();
        assert!(report.ready);
        assert_eq!(report.status, Status::Degraded);
        assert_eq!(report.degraded_codes(), ["rpki_cache_disconnected"]);
        down.store(false, Ordering::SeqCst);
        assert_eq!(health.report().status, Status::Ok);
    }

    #[test]
    fn an_unmet_requirement_is_not_ready_rather_than_degraded() {
        let health = ready();
        health.probe(Condition::RpkiDataUnavailable, Need::Required, || {
            Some("never synchronized".to_string())
        });
        let report = health.report();
        assert!(report.live);
        assert_eq!(report.status, Status::NotReady);
        assert_eq!(report.not_ready_codes(), ["rpki_data_unavailable"]);
        assert!(report.degraded.is_empty(), "the two states are distinct");
    }

    #[test]
    fn a_panicking_probe_is_reported() {
        let health = ready();
        health.probe(Condition::RpkiCacheDisconnected, Need::Optional, || {
            panic!("poisoned")
        });
        assert_eq!(
            health.report().degraded_codes(),
            ["rpki_cache_disconnected"]
        );
    }

    #[test]
    fn every_condition_has_its_own_code() {
        let codes: BTreeSet<_> = Condition::ALL.iter().map(|c| c.code()).collect();
        assert_eq!(codes.len(), Condition::ALL.len());
    }

    #[test]
    fn the_report_serializes_with_stable_field_names() {
        let health = ready();
        health.degrade(Condition::MetricsExporterDown, "bind failed");
        assert_eq!(
            serde_json::to_string(&health.report()).unwrap(),
            r#"{"status":"degraded","live":true,"ready":true,"failed":[],"not_ready":[],"degraded":[{"reason":"metrics_exporter_down","detail":"bind failed"}]}"#
        );
    }
}
