//! Task supervision: which long-lived tasks exist, what the loss of each
//! means, and the watch over them.
//!
//! Every long-lived task ends only by accident, so any completion — a return
//! or a panic — is a failure. Nothing is restarted here. A failed task either
//! ends the process ([`Supervisor::run`] returns) or leaves it degraded.
//! Retrying a BGP session after a protocol failure belongs to the session
//! task itself.
//!
//! - [`health`] — the model: liveness, readiness and degradations.
//! - [`http`] — serves it as `/livez` and `/readyz`.

pub(crate) mod health;
pub(crate) mod http;

use std::{any::Any, fmt};

use tokio::{
    task::{JoinError, JoinHandle, JoinSet},
    time::MissedTickBehavior,
};

use health::{Degradation, HEARTBEAT_INTERVAL, Health, ListenerFamily};

/// A long-lived task of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Task {
    EventLoop,
    CommandProcessor,
    ManagementApi,
    FibWriter,
    HealthListener,
    BgpListener(ListenerFamily),
    RpkiClient,
    RpkiReevaluation,
    KernelFibTracking,
    MetricsExporter,
    PeerSession,
}

/// What losing a task does to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailurePolicy {
    /// The process exits with a failure status. The code names the loss in
    /// the health report.
    Exit(&'static str),
    /// The daemon carries on, impaired.
    Degrade(Degradation),
}

impl Task {
    /// Every task, so that each has a failure counter from the start.
    pub(crate) const ALL: [Self; 12] = [
        Self::EventLoop,
        Self::CommandProcessor,
        Self::ManagementApi,
        Self::FibWriter,
        Self::HealthListener,
        Self::BgpListener(ListenerFamily::Ipv4),
        Self::BgpListener(ListenerFamily::Ipv6),
        Self::RpkiClient,
        Self::RpkiReevaluation,
        Self::KernelFibTracking,
        Self::MetricsExporter,
        Self::PeerSession,
    ];

    /// The `task` label of `pathvectord_task_failures_total`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::EventLoop => "event_loop",
            Self::CommandProcessor => "command_processor",
            Self::ManagementApi => "management_api",
            Self::FibWriter => "fib_writer",
            Self::HealthListener => "health_listener",
            Self::BgpListener(ListenerFamily::Ipv4) => "bgp_listener_ipv4",
            Self::BgpListener(ListenerFamily::Ipv6) => "bgp_listener_ipv6",
            Self::RpkiClient => "rpki_client",
            Self::RpkiReevaluation => "rpki_reevaluation",
            Self::KernelFibTracking => "kernel_fib_tracking",
            Self::MetricsExporter => "metrics_exporter",
            Self::PeerSession => "peer_session",
        }
    }

    /// The failure policy. `ARCHITECTURE.md` documents the same table.
    pub(crate) fn policy(self) -> FailurePolicy {
        use FailurePolicy::{Degrade, Exit};
        match self {
            Self::EventLoop => Exit("event_loop_stopped"),
            Self::CommandProcessor => Exit("command_processor_stopped"),
            Self::ManagementApi => Exit("management_api_stopped"),
            Self::FibWriter => Exit("fib_writer_stopped"),
            Self::HealthListener => Exit("health_listener_stopped"),
            Self::BgpListener(family) => Degrade(Degradation::BgpListenerDown(family)),
            Self::RpkiClient => Degrade(Degradation::RpkiClientStopped),
            Self::RpkiReevaluation => Degrade(Degradation::RpkiReevaluationStopped),
            Self::KernelFibTracking => Degrade(Degradation::KernelFibTrackingUnavailable),
            Self::MetricsExporter => Degrade(Degradation::MetricsExporterDown),
            Self::PeerSession => Degrade(Degradation::PeerSessionTaskDead),
        }
    }
}

/// Records that `task` is gone: logs it, counts it and applies its policy to
/// the health record.
pub(crate) fn task_failed(health: &Health, task: Task, detail: &str) {
    crate::metrics::on_task_failure(task);
    match task.policy() {
        FailurePolicy::Exit(code) => {
            tracing::error!(task = task.label(), detail, "required task lost");
            health.fail(code, detail);
        }
        FailurePolicy::Degrade(degradation) => {
            tracing::error!(
                task = task.label(),
                detail,
                reason = degradation.code(),
                "task lost — running degraded"
            );
            health.degrade(degradation, detail);
        }
    }
}

/// What a task hands back when it ends, as text for the health report.
pub(crate) trait TaskExit: Send + 'static {
    fn detail(self) -> String;
}

impl TaskExit for () {
    fn detail(self) -> String {
        "returned".to_string()
    }
}

impl<E: fmt::Display + Send + 'static> TaskExit for Result<(), E> {
    fn detail(self) -> String {
        match self {
            Ok(()) => "returned".to_string(),
            Err(e) => e.to_string(),
        }
    }
}

fn describe<T: TaskExit>(outcome: Result<T, JoinError>) -> String {
    match outcome {
        Ok(value) => value.detail(),
        Err(e) if e.is_panic() => format!("panicked: {}", panic_message(e.into_panic())),
        Err(e) => e.to_string(),
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(message) => *message,
        Err(payload) => payload
            .downcast_ref::<&str>()
            .map_or_else(|| "(no message)".to_string(), ToString::to_string),
    }
}

/// Why the daemon is exiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FatalFailure {
    pub(crate) task: Task,
    pub(crate) detail: String,
}

impl fmt::Display for FatalFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} lost: {}", self.task.label(), self.detail)
    }
}

/// Watches the daemon's tasks.
pub(crate) struct Supervisor {
    health: Health,
    required: JoinSet<FatalFailure>,
}

impl Supervisor {
    pub(crate) fn new(health: Health) -> Self {
        Self {
            health,
            required: JoinSet::new(),
        }
    }

    /// Watches `handle`, applying `task`'s policy when it ends.
    ///
    /// The failure is recorded as soon as the task ends, whether or not
    /// [`run`](Self::run) has been reached.
    pub(crate) fn watch<T: TaskExit>(&mut self, task: Task, handle: JoinHandle<T>) {
        let health = self.health.clone();
        let watcher = async move {
            let detail = describe(handle.await);
            task_failed(&health, task, &detail);
            FatalFailure { task, detail }
        };
        match task.policy() {
            FailurePolicy::Exit(_) => {
                self.required.spawn(watcher);
            }
            FailurePolicy::Degrade(_) => {
                tokio::spawn(watcher);
            }
        }
    }

    /// Waits for the loss of a required task, publishing the health gauges
    /// while it does. The caller exits the process.
    pub(crate) async fn run(mut self) -> FatalFailure {
        let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut was_ready = false;
        loop {
            tokio::select! {
                Some(lost) = self.required.join_next() => {
                    // A watcher cannot panic: it only logs and records.
                    return lost.expect("task watcher");
                }
                _ = tick.tick() => {
                    let report = self.health.report();
                    crate::metrics::publish_health(&report);
                    if report.ready != was_ready {
                        was_ready = report.ready;
                        if was_ready {
                            tracing::info!("daemon ready");
                        } else {
                            tracing::warn!(reasons = ?report.not_ready, "daemon not ready");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;

    async fn lost(supervisor: Supervisor) -> FatalFailure {
        tokio::time::timeout(Duration::from_secs(5), supervisor.run())
            .await
            .expect("no failure surfaced")
    }

    #[tokio::test]
    async fn a_panicking_required_task_is_fatal() {
        let health = Health::new();
        let mut supervisor = Supervisor::new(health.clone());
        let task: JoinHandle<()> = tokio::spawn(async { panic!("boom") });
        supervisor.watch(Task::CommandProcessor, task);
        let failure = lost(supervisor).await;
        assert_eq!(failure.task, Task::CommandProcessor);
        assert_eq!(failure.detail, "panicked: boom");
        let report = health.report();
        assert!(!report.live);
        assert_eq!(report.failed[0].reason, "command_processor_stopped");
    }

    #[tokio::test]
    async fn a_required_task_that_returns_is_fatal() {
        let mut supervisor = Supervisor::new(Health::new());
        supervisor.watch(Task::EventLoop, tokio::spawn(async {}));
        assert_eq!(lost(supervisor).await.task, Task::EventLoop);
    }

    #[tokio::test]
    async fn the_loss_of_a_degradable_task_does_not_end_the_daemon() {
        let health = Health::new();
        let mut supervisor = Supervisor::new(health.clone());
        supervisor.watch(
            Task::MetricsExporter,
            tokio::spawn(async { Err::<(), _>("accept failed") }),
        );
        let run = tokio::time::timeout(Duration::from_millis(200), supervisor.run()).await;
        assert!(run.is_err(), "the supervisor must keep running");
        let report = health.report();
        assert!(report.live);
        assert_eq!(report.degraded_codes(), ["metrics_exporter_down"]);
        assert_eq!(report.degraded[0].detail.as_deref(), Some("accept failed"));
    }

    #[test]
    fn failures_are_counted_per_task() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let mut supervisor = Supervisor::new(Health::new());
                supervisor.watch(Task::FibWriter, tokio::spawn(async {}));
                lost(supervisor).await;
            });
        });
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .any(|(key, _, _, value)| {
                key.key().name() == "pathvectord_task_failures_total"
                    && key.key().labels().any(|l| l.value() == "fib_writer")
                    && value == DebugValue::Counter(1)
            });
        assert!(counted);
    }

    #[test]
    fn the_policy_table() {
        let fatal: Vec<_> = Task::ALL
            .into_iter()
            .filter(|t| matches!(t.policy(), FailurePolicy::Exit(_)))
            .map(Task::label)
            .collect();
        assert_eq!(
            fatal,
            [
                "event_loop",
                "command_processor",
                "management_api",
                "fib_writer",
                "health_listener"
            ]
        );
    }
}
