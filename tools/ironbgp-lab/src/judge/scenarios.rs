//! The scenarios: what the controller asks for, and what the lab does to the
//! session or the daemon meanwhile. Every scenario drives both address
//! families, interleaved, except `v4-only` and `v6-only`, which leave one
//! family empty on purpose.
//!
//! Prefixes come from documentation and benchmarking ranges: IPv4
//! 198.18.0.0/16 (RFC 2544) for the small scenarios, 100.64.0.0/10
//! (RFC 6598) for the large ones; IPv6 2001:db8::/32 (RFC 3849).

use std::collections::BTreeMap;
use std::time::Duration;

use clap::ValueEnum;
use serde::Serialize;

use super::driver::{Cut, Driver, Mutant, Req};
use super::limit::{Action, Mode};
use super::model::{Attrs, Family, Net, Origin, What, community};
use super::run::Opts;
use crate::exec::{docker_exec, now, run};
use crate::lab::Lab;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scenario {
    /// Low pressure: single slow changes, attribute changes, re-announcing
    /// an unchanged route, withdrawing an absent one, routes the router
    /// refuses.
    Low,
    /// Load: a bulk table (--routes), bursts of churn, then a short soak.
    Load,
    /// Rapid flips of single prefixes, within and across the MRAI window.
    Flips,
    /// Covering and overlapping prefixes changed independently.
    Overlap,
    /// Blocks replaced by overlapping ones, make before break, behind a
    /// large batch: a /24 split into /25s, into /32s, into /25s then /26s,
    /// and by single calls, then each merged back, behind a large
    /// withdrawal (`judge.wire.coverage`, #673).
    Replace,
    /// Changes that land on batch boundaries (the daemon's and the driver's).
    BatchBoundary,
    /// The controller disconnects mid-batch, reconnects and sends again.
    Reconnect,
    /// The router resets the session under churn.
    Flap,
    /// ironbgpd stopped (SIGTERM, then SIGKILL) and restarted; the
    /// controller replays.
    Restart,
    /// Routes the router's import policy refuses.
    Refusal,
    /// The export policy toward the router turns to reject mid-run.
    PolicyReject,
    /// Reject mid-run, changes while rejected, then accept again.
    PolicyAccept,
    /// Low pressure with IPv6 empty.
    V4Only,
    /// Low pressure with IPv4 empty.
    V6Only,
    /// The link to the router cut for a sixth of the hold time, with
    /// changes made meanwhile: the session must survive and the changes
    /// arrive once the link is back. At `XRd`, BGP alone is cut.
    PartitionShort,
    /// The link cut for longer than the hold time, with changes made
    /// meanwhile: both ends' hold timers expire, and a new session must
    /// bring the router to the controller's table. At `XRd`, BGP alone is
    /// cut.
    PartitionLong,
    /// The router's BGP process restarts under churn (FRR: bgpd killed and
    /// started again by watchfrr; XRd: `process restart bgp`).
    RouterRestart,
    /// The controller restarts: its connection is dropped, and the new one
    /// reads what the daemon originates and sends its whole table again,
    /// every route the same as before, and withdraws what it no longer
    /// wants, all already withdrawn.
    ControllerRestart,
    /// The same originate, and the same withdraw, sent more than once, in
    /// one call and in several.
    Duplicates,
    /// The controller's call cut between two batches, and after the daemon
    /// has applied a whole batch but before the answer is read; the batch
    /// is then sent again. (`reconnect` cuts mid-batch.)
    Cuts,
    /// ironbgpd killed (SIGKILL) under a table; while it is down the
    /// controller withdraws routes, a route's expiry passes and a new route
    /// is wanted; the new process gets the resulting table. The router must
    /// end with exactly that table.
    SpeakerOutage,
    /// `--graceful-restart` only: `speaker-outage` with a controller that
    /// reconciles. Once the new session is Established, and while its initial
    /// update is still being sent, the controller asks again, one call each,
    /// for the removals it decided during the outage, which the new process
    /// never held. ADR-103: each must reach the router before End-of-RIB
    /// (`judge.gr.reconciled`). Needs a table whose initial update outlasts
    /// the controller's reaction (`--restart-routes`, some 100,000). The only
    /// scenario that fails without ADR-103: where End-of-RIB comes within the
    /// withdrawal limit, `restart` passes either way.
    OutageReconcile,
    /// The speaker's host is lost: its side of the link goes silent (no
    /// FIN, no RST) and its container is destroyed, for longer than the
    /// Hold Time, so the router's Hold Timer detects it. While it is down
    /// the controller withdraws routes, a route's expiry passes and a new
    /// route is wanted. A new container comes up in the same network
    /// namespace with the same persistent state directory, where the
    /// restart marker is; the controller reconciles it from its own desired
    /// set. The router must end with exactly that table; the recovery
    /// timeline is recorded (`judge.recovery`).
    HostLoss,
    /// The router's OPEN carries the wrong AS, so the speaker refuses it
    /// (#164); changes meanwhile; then the router is corrected, and nothing
    /// is done to ironbgpd. The router is passive, so only the speaker's own
    /// retry can bring the session back; the router must end with exactly
    /// the controller's table (`judge.corrected_peer`).
    CorrectedPeer,
    /// The router's maximum-prefix limit crossed by a burst, the router set
    /// to log only (`limit.rs`).
    LimitWarn,
    /// The same, the router set to end the session.
    LimitTeardown,
    /// The same, with a time after which the session may come back.
    LimitTimer,
    /// The same, the router set to drop what is over the limit (XR, Junos).
    LimitDiscard,
    /// The same, the router set to hide it (Junos).
    LimitHide,
    /// Routes the import policy refuses take the received count, and not the
    /// accepted one, over the limit.
    LimitCounts,
    /// ironbgpd's own limit (`max_originated_routes_v4`) below the router's,
    /// and a controller that asks for more.
    LimitOwn,
    /// `--graceful-restart` only: as `restart`'s first stop, with
    /// `shutdown_mode = "withdraw"`. The SIGTERM ends the session with a
    /// Hard Reset (a Cease without "N", ADR-026), so the router must remove
    /// the routes at the stop (RFC 8538 §3.2, RFC 4724 §4).
    WithdrawStop,
    /// `--graceful-restart` only: `restart` (SIGTERM, then SIGKILL) without
    /// `forwarding_state_after_crash`. The router keeps the routes stale
    /// while the speaker is down; the new process's OPEN has F = 0 (RFC 4724
    /// §4.1), so the router removes them at that OPEN (§4.2) and the replay
    /// installs them again.
    RetainNoF,
    /// `--graceful-restart` only: ironbgpd killed (SIGKILL), and the
    /// controller's replay paced over `replay_timeout` and 30 s more, so the
    /// timeout starts the session with part of the table (F = 0, ADR-073's
    /// amendment), the rest follows, and the late `CompleteReplay` answers
    /// `TIMED_OUT`. End-of-RIB comes only after it (ADR-062).
    SlowReplay,
}

impl Scenario {
    #[must_use]
    pub fn name(self) -> String {
        self.to_possible_value()
            .map(|v| v.get_name().to_owned())
            .unwrap_or_default()
    }

    /// Whether the scenario sends routes into the refused ranges in both
    /// families, so that the refusal verdict is declared.
    #[must_use]
    pub fn refusal(self) -> bool {
        matches!(self, Scenario::Low | Scenario::Refusal)
    }

    /// Whether the scenario cuts the link, so that `judge.partition` is
    /// declared.
    #[must_use]
    pub fn partition(self) -> bool {
        matches!(self, Scenario::PartitionShort | Scenario::PartitionLong)
    }

    /// Whether the scenario ends the BGP session on purpose (the router
    /// clears it, either process restarts, or the link is cut for longer
    /// than the hold time). Only then may a session's end stand in for a
    /// withdrawal (`judge.latency.session_end`, #606); in every other
    /// scenario, `partition-short` included, the session must survive.
    #[must_use]
    pub fn ends_sessions(self) -> bool {
        matches!(
            self,
            Scenario::Flap
                | Scenario::Restart
                | Scenario::PartitionLong
                | Scenario::RouterRestart
                | Scenario::SpeakerOutage
                | Scenario::OutageReconcile
                | Scenario::HostLoss
                | Scenario::CorrectedPeer
                | Scenario::WithdrawStop
                | Scenario::RetainNoF
                | Scenario::SlowReplay
        ) || self.limit().is_some_and(Mode::ends_sessions)
    }

    /// Restarts that try one of the speaker's Graceful Restart settings, so
    /// they mean nothing without it. `all` leaves them out; `restarts`
    /// runs them.
    #[must_use]
    pub fn needs_graceful_restart(self) -> bool {
        Self::RESTARTS.contains(&self) || self == Scenario::OutageReconcile
    }

    /// Whether the controller reconciles after an outage
    /// (`judge.gr.reconciled`).
    #[must_use]
    pub fn reconciles(self) -> bool {
        self == Scenario::OutageReconcile
    }

    /// The scenarios whose table `--restart-routes` sizes.
    #[must_use]
    pub fn takes_restart_routes(self) -> bool {
        matches!(
            self,
            Scenario::Restart | Scenario::SpeakerOutage | Scenario::HostLoss
        ) || self.needs_graceful_restart()
    }

    /// The scenarios `--scenario restarts` runs, in order.
    pub const RESTARTS: [Scenario; 3] = [
        Scenario::WithdrawStop,
        Scenario::RetainNoF,
        Scenario::SlowReplay,
    ];

    /// Settings this scenario changes in the speaker's `--graceful-restart`
    /// configuration (`run::GR_SPEAKER`): `(key, value)`, applied before a
    /// mutant's. `forwarding_state_after_crash` needs `retain`, so a
    /// `withdraw` stop turns it off too.
    #[must_use]
    pub fn gr_settings(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Scenario::WithdrawStop => &[
                ("shutdown_mode", "\"withdraw\""),
                ("forwarding_state_after_crash", "false"),
            ],
            Scenario::RetainNoF => &[("forwarding_state_after_crash", "false")],
            _ => &[],
        }
    }

    /// Whether this scenario's speaker has `forwarding_state_after_crash =
    /// "replay"` (`checks::Gr::replay_f`): what its configuration says, not
    /// what a mutant makes of it.
    #[must_use]
    pub fn replay_f(self) -> bool {
        !self
            .gr_settings()
            .iter()
            .any(|(k, v)| *k == "forwarding_state_after_crash" && *v == "false")
    }

    /// The limit scenarios, and what each tries.
    #[must_use]
    pub fn limit(self) -> Option<Mode> {
        Some(match self {
            Scenario::LimitWarn => Mode::At(Action::Warn),
            Scenario::LimitTeardown => Mode::At(Action::Teardown),
            Scenario::LimitTimer => Mode::At(Action::Timer),
            Scenario::LimitDiscard => Mode::At(Action::Discard),
            Scenario::LimitHide => Mode::At(Action::Hide),
            Scenario::LimitCounts => Mode::Counts,
            Scenario::LimitOwn => Mode::Own,
            _ => return None,
        })
    }

    /// Whether the scenario can run against `router`: the limits that keep
    /// the session need a router with that action.
    #[must_use]
    pub fn runs_on(self, router: super::router::Kind) -> bool {
        use super::router::Kind;
        match self {
            Scenario::LimitDiscard => router != Kind::Frr,
            Scenario::LimitHide => router == Kind::Vjunos,
            _ => true,
        }
    }

    /// The scenarios `--scenario limits` runs, in order. `all` leaves them
    /// out: each is about the router's configuration as much as ironbgpd.
    pub const LIMITS: [Scenario; 7] = [
        Scenario::LimitWarn,
        Scenario::LimitTeardown,
        Scenario::LimitTimer,
        Scenario::LimitDiscard,
        Scenario::LimitHide,
        Scenario::LimitCounts,
        Scenario::LimitOwn,
    ];

    /// The scenarios `--scenario all` runs, in order.
    pub const ALL: [Scenario; 23] = [
        Scenario::Low,
        Scenario::V4Only,
        Scenario::V6Only,
        Scenario::Refusal,
        Scenario::Overlap,
        Scenario::Replace,
        Scenario::Flips,
        Scenario::BatchBoundary,
        Scenario::Reconnect,
        Scenario::PolicyReject,
        Scenario::PolicyAccept,
        Scenario::Flap,
        Scenario::Restart,
        Scenario::Duplicates,
        Scenario::Cuts,
        Scenario::ControllerRestart,
        Scenario::RouterRestart,
        Scenario::PartitionShort,
        Scenario::PartitionLong,
        Scenario::SpeakerOutage,
        Scenario::HostLoss,
        Scenario::CorrectedPeer,
        Scenario::Load,
    ];

    /// Drives the scenario.
    ///
    /// # Errors
    ///
    /// When a request or a lab action fails.
    pub async fn run(self, ctx: &mut Ctx<'_>) -> Result<(), String> {
        let both = [Family::Ipv4, Family::Ipv6];
        match self {
            Scenario::Low => low(ctx, &both, true).await,
            Scenario::V4Only => low(ctx, &[Family::Ipv4], false).await,
            Scenario::V6Only => low(ctx, &[Family::Ipv6], false).await,
            Scenario::Load => load(ctx).await,
            Scenario::Flips => flips(ctx).await,
            Scenario::Overlap => overlap(ctx).await,
            Scenario::Replace => replace(ctx).await,
            Scenario::BatchBoundary => batch_boundary(ctx).await,
            Scenario::Reconnect => reconnect(ctx).await,
            Scenario::Flap => flap(ctx).await,
            // `retain-no-f` is `restart` with one setting changed.
            Scenario::Restart | Scenario::RetainNoF => restart(ctx).await,
            Scenario::Refusal => refusal(ctx).await,
            Scenario::PolicyReject => policy(ctx, false).await,
            Scenario::PolicyAccept => policy(ctx, true).await,
            Scenario::PartitionShort => partition(ctx, false).await,
            Scenario::PartitionLong => partition(ctx, true).await,
            Scenario::RouterRestart => router_restart(ctx).await,
            Scenario::ControllerRestart => controller_restart(ctx).await,
            Scenario::Duplicates => duplicates(ctx).await,
            Scenario::Cuts => cuts(ctx).await,
            Scenario::SpeakerOutage => speaker_outage(ctx, false).await,
            Scenario::OutageReconcile => speaker_outage(ctx, true).await,
            Scenario::HostLoss => host_loss(ctx).await,
            Scenario::CorrectedPeer => corrected_peer(ctx).await,
            Scenario::WithdrawStop => withdraw_stop(ctx).await,
            Scenario::SlowReplay => slow_replay(ctx).await,
            Scenario::LimitWarn
            | Scenario::LimitTeardown
            | Scenario::LimitTimer
            | Scenario::LimitDiscard
            | Scenario::LimitHide
            | Scenario::LimitCounts
            | Scenario::LimitOwn => match self.limit() {
                Some(mode) => super::limit::drive(ctx, mode).await,
                None => Err("not a limit scenario".into()),
            },
        }
    }
}

/// What a scenario works with.
pub struct Ctx<'a> {
    pub driver: Driver,
    pub lab: &'a Lab,
    pub router: &'a super::router::Router,
    pub opts: &'a Opts,
    /// BGP sessions the run will have had: 1, plus each reset.
    pub sessions: usize,
    /// Times ironbgpd will have started: 1, plus each restart.
    pub starts: usize,
    /// The router's table read while the session was down
    /// (`run::reads_outage`): what it retained. Saved as they are made
    /// (`outage`).
    pub outage_reads: Vec<super::outage::Read>,
    /// The run's directory: `host-loss` keeps the speaker's state directory
    /// there (`speaker-state`, the topology's IRONBGP_LAB_SPEAKER_STATE).
    pub run_dir: std::path::PathBuf,
    /// The logs of speaker containers destroyed by `host-loss`, oldest
    /// first: their starts count with the current container's.
    pub lost_speaker_logs: String,
    /// `host-loss`: what the harness did and saw (`judge.host_loss`,
    /// `judge.recovery`).
    pub host_loss: Option<super::recovery::HostLoss>,
    /// `corrected-peer`: what the harness did and saw
    /// (`judge.corrected_peer`).
    pub corrected: Option<super::corrected::Corrected>,
    /// The limit scenarios: what the harness did and saw (`judge.limit.*`).
    pub limited: Option<super::limit::Limited>,
}

impl Ctx<'_> {
    async fn step(&mut self, phase: &str, reqs: Vec<Req>) -> Result<(), String> {
        self.driver.apply(phase, reqs).await
    }

    async fn gap(&self) {
        tokio::time::sleep(Duration::from_secs_f64(self.opts.gap)).await;
    }

    /// Waits until the router reports the session Established in both
    /// families again.
    async fn wait_session(&self, timeout: f64) -> Result<(), String> {
        self.wait_session_every(timeout, Duration::from_millis(200))
            .await
    }

    /// As `wait_session`, asking the router every `every`: shorter for a
    /// controller that acts the moment the session is up.
    async fn wait_session_every(&self, timeout: f64, every: Duration) -> Result<(), String> {
        let deadline = now() + timeout;
        loop {
            if self.router.established().await {
                return Ok(());
            }
            if now() > deadline {
                return Err(format!("session not Established again within {timeout} s"));
            }
            tokio::time::sleep(every).await;
        }
    }

    /// The router resets the session (`clear bgp`, a hard reset with a
    /// Cease NOTIFICATION).
    async fn flap_session(&mut self, phase: &str) -> Result<(), String> {
        self.driver
            .note(phase, "router: clear bgp 198.51.100.2 (hard reset)")?;
        self.router.clear().await?;
        self.sessions += 1;
        Ok(())
    }

    async fn speaker_starts(&self) -> Result<usize, String> {
        let o = run(
            "docker",
            &["logs", &self.lab.container("speaker")],
            Duration::from_secs(60),
        )
        .await?;
        Ok(o.stdout
            .lines()
            .filter(|l| l.contains("judge: ironbgpd start"))
            .count())
    }

    /// Stops ironbgpd with `signal`; the entrypoint starts it again. Waits
    /// for the new process's API, then replays every wanted route.
    async fn restart_daemon(&mut self, phase: &str, signal: &str) -> Result<(), String> {
        self.stop_daemon(phase, signal).await?;
        self.replay_after_restart(phase).await
    }

    /// The controller's replay to a new process: the router's table read
    /// first, while the session is held down (`run::reads_outage`), then
    /// every wanted route, then, with Graceful Restart, `CompleteReplay`
    /// (ADR-019, ADR-062).
    async fn replay_after_restart(&mut self, phase: &str) -> Result<(), String> {
        self.read_outage(phase).await?;
        self.driver
            .note(phase, "ironbgpd answering again; replaying")?;
        self.driver.replay(&format!("{phase}-replay")).await?;
        if matches!(self.opts.mutant, Some(Mutant::NoCompleteReplay(_))) {
            return self
                .driver
                .note(phase, "lab mutant: no CompleteReplay after the replay");
        }
        if self.opts.graceful_restart {
            let outcome = self
                .driver
                .complete_replay(&format!("{phase}-complete"))
                .await?;
            // The pilot's controller replays well within replay_timeout:
            // anything but a release by this call means it did not.
            if outcome != "Released" {
                return Err(format!(
                    "{phase}: CompleteReplay answered {outcome}, not Released"
                ));
            }
        }
        Ok(())
    }

    /// Reads the router's table while the session is down, when the run
    /// asks for it (`run::reads_outage`). The session must be down, or the
    /// read shows nothing about retention.
    async fn read_outage(&mut self, phase: &str) -> Result<(), String> {
        if !super::run::reads_outage(self.opts) {
            return Ok(());
        }
        if self.router.established().await {
            return Err(format!(
                "{phase}: the session is Established at the router, so its table shows no outage"
            ));
        }
        let t = now();
        let tag = super::outage::tag(self.outage_reads.len());
        let mut dir = crate::evidence::RunDir::existing(&self.run_dir);
        let (ribs, _) = self.router.read(Some(&mut dir), &tag).await?;
        self.driver.note(
            phase,
            &format!(
                "router read while the session is down: {} routes, {} stale",
                ribs.values().map(|r| r.routes.len()).sum::<usize>(),
                ribs.values().map(|r| r.stale.len()).sum::<usize>()
            ),
        )?;
        self.outage_reads.push((t, ribs));
        super::outage::save_index(&mut dir, &self.outage_reads);
        if !dir.write_errors.is_empty() {
            return Err(format!("{phase}: {}", dir.write_errors.join("; ")));
        }
        // The replay waited for this read, which a real controller does not.
        self.driver.mark(phase, What::Paused { since: t })
    }

    /// Waits until ironbgpd has handed the router's session the whole table
    /// (`Driver::wait_table_sent`), within the latency limit, and notes how
    /// long that took. Before a stop: a large table takes longer to send
    /// than the scenarios' soaks.
    async fn table_sent(&mut self, phase: &str) -> Result<(), String> {
        let s = self.driver.wait_table_sent(self.opts.latency_limit).await?;
        self.driver.note(
            phase,
            &format!("ironbgpd's table all sent, {s:.1} s after asking"),
        )
    }

    /// Stops ironbgpd with `signal`, waits for the entrypoint to start it
    /// again and for its API, and reconnects the controller.
    async fn stop_daemon(&mut self, phase: &str, signal: &str) -> Result<(), String> {
        let before = self.speaker_starts().await?;
        self.driver
            .note(phase, &format!("ironbgpd stopped with SIG{signal}"))?;
        docker_exec(
            &self.lab.container("speaker"),
            // The image has no procps; the entrypoint writes the pid.
            &[
                "sh",
                "-c",
                &format!("kill -{signal} \"$(cat /tmp/ironbgpd.pid)\""),
            ],
            Duration::from_secs(30),
        )
        .await?;
        let deadline = now() + 60.0;
        while self.speaker_starts().await? <= before {
            if now() > deadline {
                return Err("ironbgpd did not start again within 60 s".into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.starts += 1;
        self.sessions += 1;
        self.driver.reconnect()?;
        self.driver.wait_api_empty(60.0).await
    }
}

/// `tc` on the session's link, in the speaker's namespace and in the
/// router's (from the capture sidecar, which shares it). The qdisc drops
/// every packet leaving either end, before the capture's tap on the
/// router's side, so the capture sees only what crossed.
///
/// `XRd`: the session runs over the management network, which also carries
/// the controller's API and XR's BMP, so only BGP (TCP port 179, either
/// way) is dropped, by a filter on the egress of the speaker's eth0 (from
/// the capture sidecar, which shares the speaker's namespace) and of XR's
/// eth0 (from a one-shot container in XR's namespace). Both drop before the
/// capture's tap in the speaker's namespace, so it sees only what crossed.
async fn link_qdisc(lab: &Lab, router: super::router::Kind, add: bool) -> Result<(), String> {
    if router == super::router::Kind::Xrd {
        let script = if add {
            "tc qdisc add dev eth0 root handle 1: prio && \
             tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dport 179 0xffff action drop && \
             tc filter add dev eth0 parent 1: protocol ip prio 2 u32 match ip sport 179 0xffff action drop"
        } else {
            "tc qdisc del dev eth0 root"
        };
        docker_exec(
            &lab.container("capture"),
            &["sh", "-c", script],
            Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("tc in the speaker's namespace: {e}"))?;
        let netns = format!("container:{}", lab.container("router"));
        let o = run(
            "docker",
            &[
                "run",
                "--rm",
                "--network",
                &netns,
                "--cap-add",
                "NET_ADMIN",
                super::run::TSHARK_IMAGE,
                "sh",
                "-c",
                script,
            ],
            Duration::from_secs(60),
        )
        .await?;
        if !o.success() {
            return Err(format!("tc in the router's namespace: {}", o.stderr.trim()));
        }
        return Ok(());
    }
    let verb = if add { "add" } else { "del" };
    for node in ["speaker", "capture"] {
        docker_exec(
            &lab.container(node),
            &[
                "tc", "qdisc", verb, "dev", "eth1", "root", "netem", "loss", "100%",
            ],
            Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("tc qdisc {verb} in {node}: {e}"))?;
    }
    Ok(())
}

impl Ctx<'_> {
    /// Cuts the link between the speaker and the router, then records the
    /// cut (`What::Link`), so that nothing is recorded as cut that was not.
    /// The `partition-noop` control records it and leaves the link up.
    async fn cut_link(&mut self, phase: &str) -> Result<(), String> {
        if matches!(self.opts.mutant, Some(Mutant::PartitionNoop(_))) {
            self.driver
                .note(phase, "lab mutant: the cut is recorded, the link left up")?;
        } else {
            link_qdisc(self.lab, self.router.kind, true).await?;
        }
        self.driver.mark(phase, What::Link { up: false })
    }

    /// Records the restore, then restores the link.
    async fn restore_link(&mut self, phase: &str) -> Result<(), String> {
        self.driver.mark(phase, What::Link { up: true })?;
        if !matches!(self.opts.mutant, Some(Mutant::PartitionNoop(_))) {
            link_qdisc(self.lab, self.router.kind, false).await?;
        }
        Ok(())
    }

    /// The hold time the session negotiated, from the router.
    async fn hold_time(&self) -> Result<f64, String> {
        if self.router.kind == super::router::Kind::Vjunos {
            return self
                .router
                .junos_neighbor()
                .await?
                .and_then(|n| n.hold)
                .filter(|h| *h > 0.0)
                .ok_or_else(|| "no hold time in show bgp neighbor".to_owned());
        }
        if self.router.kind == super::router::Kind::Xrd {
            let out = docker_exec(
                &self.router.container,
                &[
                    "/pkg/bin/xr_cli",
                    &format!("show bgp neighbor {}", super::model::SPEAKER_V4),
                ],
                Duration::from_secs(60),
            )
            .await?
            .stdout;
            return parse_xr_hold(&out);
        }
        let out = docker_exec(
            &self.router.container,
            &[
                "vtysh",
                "-c",
                &format!("show bgp neighbors {} json", super::model::SPEAKER_V4),
            ],
            Duration::from_secs(30),
        )
        .await?
        .stdout;
        parse_hold_ms(&out).map(|ms| ms / 1000.0)
    }
}

/// The hold time in use, from XR's `show bgp neighbor <peer>` ("Hold time
/// is 90, keepalive interval is 30 seconds").
fn parse_xr_hold(text: &str) -> Result<f64, String> {
    text.lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("Hold time is ")?
                .split(',')
                .next()?
                .trim()
                .parse::<f64>()
                .ok()
        })
        .filter(|h| *h > 0.0)
        .ok_or_else(|| "no hold time in show bgp neighbor".to_owned())
}

/// `bgpTimerHoldTimeMsecs` of the one neighbour in FRR's `show bgp
/// neighbors <peer> json`: the hold time in use on the session.
fn parse_hold_ms(json: &str) -> Result<f64, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("show bgp neighbors: {e}"))?;
    v.as_object()
        .and_then(|o| o.values().next())
        .and_then(|n| n.get("bgpTimerHoldTimeMsecs"))
        .and_then(serde_json::Value::as_f64)
        .filter(|ms| *ms > 0.0)
        .ok_or_else(|| format!("no hold time in show bgp neighbors: {json}"))
}

/// A deterministic generator (xorshift64*), so a seed repeats a run.
pub struct Rng(u64);

impl Rng {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: usize) -> usize {
        #[allow(clippy::cast_possible_truncation)]
        let r = (self.next_u64() % n.max(1) as u64) as usize;
        r
    }
}

/// A varied but deterministic set of attributes for route `i`, version `v`.
#[must_use]
pub fn attrs(i: usize, v: u16) -> Attrs {
    #[allow(clippy::cast_possible_truncation)]
    let k = (i % 50) as u16;
    let mut communities = vec![community(64496, 100 + k), community(64496, 1000 + v)];
    if i.is_multiple_of(3) {
        communities.push(community(64496, 666));
    }
    #[allow(clippy::cast_possible_truncation)]
    let ii = (i % 1000) as u32;
    Attrs {
        origin: if i % 5 == 4 {
            Origin::Incomplete
        } else {
            Origin::Igp
        },
        communities,
        large: if i.is_multiple_of(2) {
            vec![[64496, u32::from(v), ii]]
        } else {
            Vec::new()
        },
        med: i.is_multiple_of(4).then_some(ii),
        local_pref: (i % 4 == 1).then_some(200),
    }
}

fn net(s: &str) -> Net {
    Net::parse(s).expect("a valid range")
}

/// Small-scenario prefix `i` of `f`: IPv4 /32s from 198.18.0.0/17, IPv6
/// /64s from 2001:db8:1000::/36.
pub(super) fn small(f: Family, i: usize) -> Net {
    match f {
        Family::Ipv4 => net("198.18.0.0/17").nth(32, i as u128),
        Family::Ipv6 => net("2001:db8:1000::/36").nth(64, i as u128),
    }
}

/// Refused prefix `i` (inside the router's refusal ranges).
pub(super) fn refused_prefix(f: Family, i: usize) -> Net {
    match f {
        Family::Ipv4 => net("198.18.255.0/24").nth(32, i as u128),
        Family::Ipv6 => net("2001:db8:ff00::/40").nth(48, i as u128),
    }
}

/// Load prefix `i`: IPv4 /32s from 100.64.0.0/10 (4M), IPv6 /64s from
/// 2001:db8:4000::/34.
fn large(f: Family, i: usize) -> Net {
    match f {
        Family::Ipv4 => net("100.64.0.0/10").nth(32, i as u128),
        Family::Ipv6 => net("2001:db8:4000::/34").nth(64, i as u128),
    }
}

fn sizes(ctx: &Ctx<'_>, cap: usize) -> (usize, usize) {
    sizes_for(ctx.opts.routes, ctx.opts.routes_v6, cap)
}

/// A restart scenario's table: `--restart-routes` when given, uncapped,
/// else `sizes` with the scenario's own cap.
fn restart_sizes(ctx: &Ctx<'_>, cap: usize) -> (usize, usize) {
    match ctx.opts.restart_routes {
        Some(n) => sizes_for(n, ctx.opts.routes_v6, usize::MAX),
        None => sizes(ctx, cap),
    }
}

/// `--restart-routes`: only for the restart scenarios, at least the
/// scenario's minimum, and within the load pool.
///
/// # Errors
///
/// When any of those does not hold.
pub fn check_restart_routes(
    scenario: Scenario,
    n: usize,
    routes_v6: Option<usize>,
) -> Result<(), String> {
    if !scenario.takes_restart_routes() {
        return Err(format!(
            "--restart-routes: not for {}, only the restart scenarios",
            scenario.name()
        ));
    }
    check_sizes(scenario, n, routes_v6)?;
    let (n4, n6) = sizes_for(n, routes_v6, usize::MAX);
    for ((f, pool), n) in POOL.into_iter().zip([n4, n6]) {
        // churn_step's new prefix is n + v; a few spare.
        if n + 16 > pool {
            return Err(format!(
                "--restart-routes: {n} {} routes; the pool holds {pool}",
                f.name()
            ));
        }
    }
    Ok(())
}

fn sizes_for(routes: usize, routes_v6: Option<usize>, cap: usize) -> (usize, usize) {
    let n4 = routes.min(cap).max(1);
    let n6 = routes_v6.unwrap_or((n4 / 4).max(1)).min(cap).max(1);
    (n4, n6)
}

/// Load prefixes per family: `large` numbers /32s in 100.64.0.0/10 and
/// /64s in 2001:db8:4000::/34.
const POOL: [(Family, usize); 2] = [(Family::Ipv4, 1 << 22), (Family::Ipv6, 1 << 30)];

/// Load prefixes the `load` scenario uses for a table of `n`: the table and
/// the new prefixes of its three bursts (`load`: `n + k * b + j` for burst
/// `k` < 3 and `j` < `b`).
/// The smallest table per family a scenario can run on. `speaker-outage`
/// and `host-loss` withdraw `large(f, n - 1)` and `large(f, n - 2)` while
/// the speaker is down; with fewer than two routes that subtraction
/// underflows after the speaker is already gone.
fn min_routes(scenario: Scenario) -> usize {
    match scenario {
        Scenario::SpeakerOutage | Scenario::OutageReconcile | Scenario::HostLoss => 2,
        _ => 1,
    }
}

fn load_needs(n: usize) -> usize {
    n + 3 * (n / 50).clamp(1, n)
}

/// Rejects, before anything is deployed, sizes a scenario's prefix pool
/// cannot hold.
///
/// # Errors
///
/// Which family's pool is too small, and the largest table it holds.
pub fn check_sizes(
    scenario: Scenario,
    routes: usize,
    routes_v6: Option<usize>,
) -> Result<(), String> {
    let (n4, n6) = sizes_for(routes, routes_v6, usize::MAX);
    let least = min_routes(scenario);
    for (f, n) in [(Family::Ipv4, n4), (Family::Ipv6, n6)] {
        if n < least {
            return Err(format!(
                "{}: {n} {} route(s); the scenario withdraws the table's last {least} \
                 while the speaker is down, so it needs at least {least}",
                scenario.name(),
                f.name()
            ));
        }
    }
    if scenario != Scenario::Load {
        return Ok(());
    }
    for ((f, pool), n) in POOL.into_iter().zip([n4, n6]) {
        if load_needs(n) > pool {
            // load_needs grows with n: the largest n that fits, by bisection.
            let (mut lo, mut hi) = (0, pool);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if load_needs(mid) <= pool {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let max = lo;
            return Err(format!(
                "load: {n} {} routes and their bursts need {} prefixes; the pool holds {pool}, \
                 so at most {max} routes",
                f.name(),
                load_needs(n)
            ));
        }
    }
    Ok(())
}

/// Bulk announcement of `n4` and `n6` load prefixes, alternating families
/// a batch at a time.
async fn bulk(ctx: &mut Ctx<'_>, n4: usize, n6: usize) -> Result<(), String> {
    let b = ctx.opts.batch.max(1);
    let (mut i4, mut i6) = (0, 0);
    while i4 < n4 || i6 < n6 {
        if i4 < n4 {
            let end = (i4 + b).min(n4);
            let reqs = (i4..end)
                .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, 0)))
                .collect();
            ctx.step("bulk", reqs).await?;
            i4 = end;
        }
        if i6 < n6 {
            let end = (i6 + b).min(n6);
            let reqs = (i6..end)
                .map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, 0)))
                .collect();
            ctx.step("bulk", reqs).await?;
            i6 = end;
        }
    }
    Ok(())
}

async fn low(ctx: &mut Ctx<'_>, fams: &[Family], with_refused: bool) -> Result<(), String> {
    // Mixed lengths: /32 and /24-ish in IPv4, /64 and /48 in IPv6.
    let p = |f: Family, i: usize| match (f, i) {
        (Family::Ipv4, 3) => net("198.18.1.0/24"),
        (Family::Ipv4, 4) => net("198.18.2.0/28"),
        (Family::Ipv6, 3) => net("2001:db8:1100::/48"),
        (Family::Ipv6, 4) => net("2001:db8:1200::/56"),
        (f, i) => small(f, i),
    };
    let mut steps: Vec<(&str, Family, Req)> = Vec::new();
    for i in 0..6 {
        for f in fams {
            steps.push(("announce", *f, Req::Announce(p(*f, i), attrs(i, 0))));
        }
    }
    for i in [0, 2, 4] {
        for f in fams {
            steps.push(("change", *f, Req::Announce(p(*f, i), attrs(i, 1))));
        }
    }
    for f in fams {
        // The same route again: nothing for the router to learn.
        steps.push(("same-again", *f, Req::Announce(p(*f, 1), attrs(1, 0))));
    }
    for i in [3, 5] {
        for f in fams {
            steps.push(("withdraw", *f, Req::Withdraw(p(*f, i))));
        }
    }
    for f in fams {
        // Never announced: nothing for the router to learn.
        steps.push(("withdraw-absent", *f, Req::Withdraw(small(*f, 200))));
        steps.push(("re-announce", *f, Req::Announce(p(*f, 3), attrs(3, 2))));
    }
    if with_refused {
        for f in fams {
            steps.push((
                "refused",
                *f,
                Req::Announce(refused_prefix(*f, 0), attrs(0, 0)),
            ));
            steps.push((
                "refused",
                *f,
                Req::Announce(refused_prefix(*f, 1), attrs(1, 0)),
            ));
        }
        for f in fams {
            steps.push((
                "refused-change",
                *f,
                Req::Announce(refused_prefix(*f, 0), attrs(0, 3)),
            ));
            steps.push(("refused-withdraw", *f, Req::Withdraw(refused_prefix(*f, 1))));
        }
    }
    for (phase, _, req) in steps {
        ctx.step(phase, vec![req]).await?;
        ctx.gap().await;
    }
    Ok(())
}

async fn refusal(ctx: &mut Ctx<'_>) -> Result<(), String> {
    for f in Family::ALL {
        let mut reqs: Vec<Req> = (0..3)
            .map(|i| Req::Announce(small(f, i), attrs(i, 0)))
            .collect();
        reqs.extend((0..3).map(|i| Req::Announce(refused_prefix(f, i), attrs(i, 0))));
        ctx.step("announce", reqs).await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step(
            "change",
            vec![
                Req::Announce(refused_prefix(f, 0), attrs(0, 1)),
                Req::Announce(small(f, 0), attrs(0, 1)),
            ],
        )
        .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step(
            "withdraw",
            vec![
                Req::Withdraw(refused_prefix(f, 1)),
                Req::Withdraw(small(f, 1)),
            ],
        )
        .await?;
    }
    Ok(())
}

async fn load(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, usize::MAX);
    bulk(ctx, n4, n6).await?;
    let mut rng = Rng::new(ctx.opts.seed);
    // Bursts of churn: a third withdrawn, a third changed, a third new.
    for k in 0..3u16 {
        for (f, n) in [(Family::Ipv4, n4), (Family::Ipv6, n6)] {
            let b = (n / 50).clamp(1, n);
            let mut picked = std::collections::BTreeSet::new();
            while picked.len() < b.min(n) {
                picked.insert(rng.below(n));
            }
            let mut reqs = Vec::new();
            for (j, i) in picked.into_iter().enumerate() {
                reqs.push(match j % 3 {
                    0 => Req::Withdraw(large(f, i)),
                    1 => Req::Announce(large(f, i), attrs(i, k + 1)),
                    _ => {
                        let new = n + usize::from(k) * b + j;
                        Req::Announce(large(f, new), attrs(new, 0))
                    }
                });
            }
            ctx.step(&format!("burst-{k}"), reqs).await?;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    soak(ctx, &mut rng, n4, n6, ctx.opts.soak, "soak").await
}

/// Single changes at `soak_rate` per second for `secs`, alternating
/// families, over the load prefixes `0..n`.
async fn soak(
    ctx: &mut Ctx<'_>,
    rng: &mut Rng,
    n4: usize,
    n6: usize,
    secs: f64,
    phase: &str,
) -> Result<(), String> {
    let end = now() + secs;
    let period = 1.0 / ctx.opts.soak_rate.max(0.1);
    let mut tick: u64 = 0;
    while now() < end {
        let (f, n) = if tick.is_multiple_of(2) {
            (Family::Ipv4, n4)
        } else {
            (Family::Ipv6, n6)
        };
        let i = rng.below(n);
        #[allow(clippy::cast_possible_truncation)]
        let v = (100 + tick % 1000) as u16;
        let req = match rng.below(3) {
            0 => Req::Withdraw(large(f, i)),
            _ => Req::Announce(large(f, i), attrs(i, v)),
        };
        ctx.step(phase, vec![req]).await?;
        tick += 1;
        tokio::time::sleep(Duration::from_secs_f64(period)).await;
    }
    Ok(())
}

async fn flips(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let mut rng = Rng::new(ctx.opts.seed);
    // Fast flips: seven changes per prefix, 0, 1, 10 and 100 ms apart,
    // ending in a random state.
    for (j, gap) in [0.0, 0.001, 0.01, 0.1].into_iter().enumerate() {
        for k in 0..7u16 {
            for f in Family::ALL {
                let p = small(f, 1000 + j);
                let last = k == 6;
                let announce = if last { rng.below(2) == 0 } else { k % 2 == 0 };
                let req = if announce {
                    Req::Announce(p, attrs(j, k))
                } else {
                    Req::Withdraw(p)
                };
                ctx.step(&format!("flip-{j}"), vec![req]).await?;
            }
            if gap > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(gap)).await;
            }
        }
    }
    // A slow flip across the MRAI window (RFC 4271 §9.2.1.1; #512):
    // changes 5, 7, 8 and 11 s apart.
    let start = now();
    for (k, at) in [0.0, 5.0, 12.0, 20.0, 31.0].into_iter().enumerate() {
        let wait = start + at - now();
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        for f in Family::ALL {
            let p = small(f, 1100);
            #[allow(clippy::cast_possible_truncation)]
            let req = if k == 2 {
                Req::Withdraw(p)
            } else {
                Req::Announce(p, attrs(1100, k as u16))
            };
            ctx.step("slow-flip", vec![req]).await?;
        }
    }
    Ok(())
}

async fn overlap(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let sets = |f: Family| -> [Net; 6] {
        match f {
            Family::Ipv4 => [
                "198.18.0.0/16",
                "198.18.1.0/24",
                "198.18.1.0/25",
                "198.18.1.0/32",
                "198.18.1.128/25",
                "198.18.1.1/32",
            ]
            .map(net),
            Family::Ipv6 => [
                "2001:db8:1000::/36",
                "2001:db8:1001::/48",
                "2001:db8:1001::/49",
                "2001:db8:1001::/128",
                "2001:db8:1001:8000::/49",
                "2001:db8:1001::1/128",
            ]
            .map(net),
        }
    };
    for f in Family::ALL {
        let reqs = sets(f)
            .iter()
            .enumerate()
            .map(|(i, p)| Req::Announce(*p, attrs(i, 0)))
            .collect();
        ctx.step("announce", reqs).await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step("withdraw-covering", vec![Req::Withdraw(sets(f)[0])])
            .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step(
            "change-one-length",
            vec![Req::Announce(sets(f)[1], attrs(1, 1))],
        )
        .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        let s = sets(f);
        ctx.step(
            "swap",
            vec![Req::Withdraw(s[2]), Req::Announce(s[0], attrs(0, 2))],
        )
        .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        let s = sets(f);
        ctx.step(
            "same-address",
            vec![Req::Withdraw(s[3]), Req::Withdraw(s[5])],
        )
        .await?;
        ctx.step("same-address", vec![Req::Announce(s[3], attrs(3, 3))])
            .await?;
    }
    Ok(())
}

/// One block's replacement: what it becomes, and how the calls are made.
struct Split {
    block: Net,
    /// The routes that replace the block, step by step: each step is
    /// announced, answered, and only then is the step before it withdrawn.
    steps: Vec<Vec<Net>>,
    /// One RPC per route (`OriginateRoute`, `WithdrawOriginatedRoute`),
    /// whose changes go ahead of a pending batch (ADR-082), else batch calls.
    singly: bool,
}

/// Every prefix of length `len` inside `p`.
fn pieces(p: Net, len: u8) -> Vec<Net> {
    (0..1u128 << (len - p.len)).map(|i| p.nth(len, i)).collect()
}

/// The blocks `replace` works on, per family: block `k` is IPv4
/// 198.18.(64 + k).0/24 or IPv6 2001:db8:104k::/48, and what each
/// becomes.
fn splits(f: Family) -> Vec<Split> {
    let block = |k: u8| match f {
        Family::Ipv4 => net("198.18.64.0/18").nth(24, u128::from(k)),
        Family::Ipv6 => net("2001:db8:1040::/44").nth(48, u128::from(k)),
    };
    // A /24 into its /25s, into its 256 /32s; the IPv6 counterparts are a
    // /48 into /49s, into 256 /56s.
    let (half, hosts, quarter) = match f {
        Family::Ipv4 => (25, 32, 26),
        Family::Ipv6 => (49, 56, 50),
    };
    vec![
        Split {
            block: block(0),
            steps: vec![pieces(block(0), half)],
            singly: false,
        },
        Split {
            block: block(1),
            steps: vec![pieces(block(1), hosts)],
            singly: false,
        },
        Split {
            block: block(2),
            steps: vec![pieces(block(2), half), pieces(block(2), quarter)],
            singly: false,
        },
        Split {
            block: block(3),
            steps: vec![pieces(block(3), half)],
            singly: true,
        },
    ]
}

/// Each block's routes from one step to the next, announcing before
/// withdrawing, all at once and as soon as each call is answered.
async fn replace_all(ctx: &mut Ctx<'_>, phase: &str, back: bool) -> Result<(), String> {
    let mut chains: Vec<(Vec<Vec<Net>>, bool)> = Vec::new();
    for f in Family::ALL {
        for s in splits(f) {
            let mut chain = vec![vec![s.block]];
            chain.extend(s.steps);
            if back {
                chain.reverse();
            }
            chains.push((chain, s.singly));
        }
    }
    let longest = chains.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    for step in 1..longest {
        for (chain, singly) in &chains {
            let Some(new) = chain.get(step) else { continue };
            let old = &chain[step - 1];
            let reqs: Vec<Req> = new
                .iter()
                .enumerate()
                .map(|(i, p)| Req::Announce(*p, attrs(i, 0)))
                .chain(old.iter().map(|p| Req::Withdraw(*p)))
                .collect();
            if *singly {
                ctx.driver.apply_singly(phase, reqs).await?;
            } else {
                // `apply` sends the announcements, waits for the answer, then
                // sends the withdrawals.
                ctx.step(phase, reqs).await?;
            }
        }
    }
    Ok(())
}

/// #673: replacing a block by overlapping routes must not uncover it at the
/// router, however far behind the session is. The blocks first, delivered;
/// then a large batch, and while the session is still sending it, every
/// block replaced (make before break: the new routes answered before the
/// old one's withdrawal is asked for); then the large batch withdrawn, and
/// while those withdrawals are still going out, everything replaced back.
/// `judge.wire.coverage` judges every UPDATE; it fails the run if no
/// replacement was made while its new routes were still on their way.
async fn replace(ctx: &mut Ctx<'_>) -> Result<(), String> {
    for f in Family::ALL {
        let reqs = splits(f)
            .iter()
            .enumerate()
            .map(|(i, s)| Req::Announce(s.block, attrs(i, 0)))
            .collect();
        ctx.step("blocks", reqs).await?;
    }
    ctx.gap().await;
    let (n4, n6) = sizes(ctx, POOL[0].1.min(POOL[1].1));
    bulk(ctx, n4, n6).await?;
    replace_all(ctx, "replace-behind-load", false).await?;
    ctx.gap().await;
    let b = ctx.opts.batch.max(1);
    for (f, n) in [(Family::Ipv4, n4), (Family::Ipv6, n6)] {
        let all: Vec<Req> = (0..n).map(|i| Req::Withdraw(large(f, i))).collect();
        for chunk in all.chunks(b) {
            ctx.step("unload", chunk.to_vec()).await?;
        }
    }
    replace_all(ctx, "replace-back-behind-unload", true).await
}

/// ironbgpd applies a batch in runs of 16 entries
/// (`crates/ironbgpd/src/daemon/outbound_queue.rs`, TIME_CHECK) and, with
/// its route store on, journals 16,384 at a time (`grpc_batch.rs`,
/// WRITE_CHUNK). One RPC each per family crosses both; the next RPC, sent
/// at once, changes the prefixes on either side of each boundary.
async fn batch_boundary(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let saved = ctx.driver.batch;
    ctx.driver.batch = usize::MAX;
    let sizes = [(Family::Ipv4, 16_384 + 17), (Family::Ipv6, 4096 + 17)];
    for (f, n) in sizes {
        let reqs = (0..n)
            .map(|i| Req::Announce(large(f, i), attrs(i, 0)))
            .collect();
        ctx.step("batch", reqs).await?;
    }
    for (f, n) in sizes {
        let edges: Vec<usize> = [15, 16, 17, 31, 32, 33, 4095, 4096, 16_383, 16_384, n - 1]
            .into_iter()
            .filter(|i| *i < n)
            .collect();
        let mut reqs: Vec<Req> = edges
            .iter()
            .map(|i| Req::Announce(large(f, *i), attrs(*i, 1)))
            .collect();
        reqs.extend(
            [14usize, 47, 4094]
                .into_iter()
                .map(|i| Req::Withdraw(large(f, i))),
        );
        ctx.step("edges", reqs).await?;
    }
    // A prefix changed in the last entry of one RPC and the first of the
    // next, with the driver's own batch size.
    ctx.driver.batch = 16;
    for f in Family::ALL {
        let reqs = (100..132)
            .map(|i| Req::Announce(large(f, i), attrs(i, 2)))
            .collect();
        ctx.step("driver-batches", reqs).await?;
        ctx.step(
            "driver-batches",
            vec![
                Req::Announce(large(f, 115), attrs(115, 3)),
                Req::Withdraw(large(f, 116)),
            ],
        )
        .await?;
    }
    ctx.driver.batch = saved;
    Ok(())
}

/// The scenario is about a batch cut off mid-way: one the daemon had
/// applied none of, or all of, when the controller let go tested less than
/// it claims, so the run fails (`harness.driver`).
fn cut_mid_batch(phase: &str, cut: Cut, announce: bool) -> Result<(), String> {
    if cut.partial(announce) {
        Ok(())
    } else {
        Err(format!(
            "reconnect: the {phase} batch was not cut mid-way ({cut:?}); \
             try a larger --routes"
        ))
    }
}

async fn reconnect(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 20_000);
    let mut reqs: Vec<Req> = (0..n4)
        .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, 0)))
        .collect();
    reqs.extend((0..n6).map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, 0))));
    let cut = ctx.driver.apply_disconnecting("announce", reqs).await?;
    cut_mid_batch("announce", cut, true)?;
    // The whole table: a smaller withdraw batch finishes before the
    // watcher's listing can see it move.
    let mut wd: Vec<Req> = (0..n4)
        .map(|i| Req::Withdraw(large(Family::Ipv4, i)))
        .collect();
    wd.extend((0..n6).map(|i| Req::Withdraw(large(Family::Ipv6, i))));
    let cut = ctx.driver.apply_disconnecting("withdraw", wd).await?;
    cut_mid_batch("withdraw", cut, false)?;
    for k in 0..3u16 {
        for f in Family::ALL {
            ctx.step(
                "after",
                vec![Req::Announce(
                    large(f, 1 + 3 * usize::from(k)),
                    attrs(1, k + 1),
                )],
            )
            .await?;
        }
        ctx.gap().await;
    }
    Ok(())
}

async fn flap(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    // One withdrawal per family, each alone, more than the withdrawal limit
    // before the reset: the reset would hide one lost on the wire from every
    // end state, so only the latency verdict can catch it (the
    // drop-withdrawals control loses exactly these two). The pause first
    // lets the table go out, so each is an UPDATE of its own.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (f, n) in [(Family::Ipv4, n4), (Family::Ipv6, n6)] {
        ctx.step("withdraw-before-flap", vec![Req::Withdraw(large(f, n - 1))])
            .await?;
    }
    tokio::time::sleep(Duration::from_secs_f64(ctx.opts.withdraw_limit + 3.0)).await;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-flap").await?;
    ctx.flap_session("flap").await?;
    soak(ctx, &mut rng, n4, n6, 5.0, "during-flap").await?;
    ctx.wait_session(120.0).await?;
    soak(ctx, &mut rng, n4, n6, 5.0, "after-flap").await
}

async fn restart(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = restart_sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    ctx.table_sent("bulk").await?;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-restart").await?;
    ctx.restart_daemon("sigterm", "TERM").await?;
    // The new session must be up before the next stop, or the run has one
    // session fewer than it counts: XRd refuses the first reconnection
    // after a Cease and takes a connect retry to come back, longer than
    // the soak (lab/xrd-judge/README.md).
    ctx.wait_session(120.0).await?;
    ctx.table_sent("sigterm").await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-sigterm").await?;
    ctx.restart_daemon("sigkill", "KILL").await?;
    ctx.wait_session(120.0).await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-sigkill").await
}

/// `withdraw-stop`: a table and churn, then ironbgpd stopped with SIGTERM
/// under `shutdown_mode = "withdraw"` (`Scenario::gr_settings`), and the
/// controller's replay to the new process; churn after.
async fn withdraw_stop(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = restart_sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    ctx.table_sent("bulk").await?;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-stop").await?;
    ctx.restart_daemon("sigterm", "TERM").await?;
    ctx.wait_session(120.0).await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-sigterm").await
}

/// Steps of `slow-replay`'s replay.
const SLOW_CHUNKS: usize = 30;

/// `slow-replay`'s replay: the table in `SLOW_CHUNKS` steps, each family
/// spread evenly over them and ending in the last, however few its routes.
/// So the last step always has routes of both families to send.
fn slow_parts(wanted: &BTreeMap<Net, Attrs>) -> Vec<Vec<Req>> {
    let mut parts: Vec<Vec<Req>> = vec![Vec::new(); SLOW_CHUNKS];
    for f in Family::ALL {
        let table: Vec<Req> = wanted
            .iter()
            .filter(|(p, _)| p.family() == f)
            .map(|(p, a)| Req::Announce(*p, a.clone()))
            .collect();
        let n = table.len();
        for (j, req) in table.into_iter().enumerate() {
            // Counted from the end, so that the last route is in the last step.
            parts[SLOW_CHUNKS - 1 - (n - 1 - j) * SLOW_CHUNKS / n].push(req);
        }
    }
    parts
}

/// `slow-replay`: a table, then ironbgpd killed (SIGKILL). The controller
/// replays the table to the new process in `SLOW_CHUNKS` even steps over
/// `replay_timeout` and 30 s more (`slow_parts`), so the timeout starts the
/// session part way through (ADR-019); then `CompleteReplay`, which must
/// answer `TIMED_OUT`. The run fails (`harness.driver`) unless routes of
/// both families were still to be replayed when the router was seen
/// Established: otherwise the timeout cut nothing short. Changes follow on
/// the new session.
async fn slow_replay(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = restart_sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    ctx.table_sent("bulk").await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    ctx.stop_daemon("outage", "KILL").await?;
    ctx.read_outage("outage").await?;
    ctx.driver
        .note("outage", "ironbgpd answering again; replaying slowly")?;
    let parts = slow_parts(&ctx.driver.wanted);
    #[allow(clippy::cast_precision_loss)]
    let pace = (ctx.opts.replay_timeout as f64 + 30.0) / SLOW_CHUNKS as f64;
    let start = now();
    let mut opened = None;
    for (i, part) in parts.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        let wait = start + pace * i as f64 - now();
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        if opened.is_none() && ctx.router.established().await {
            opened = Some(i);
            let left = |f: Family| {
                parts[i..]
                    .iter()
                    .flatten()
                    .filter(|r| r.prefix().family() == f)
                    .count()
            };
            let (v4, v6) = (left(Family::Ipv4), left(Family::Ipv6));
            ctx.driver.note(
                "outage",
                &format!(
                    "session Established at the router before replay step {i} of {SLOW_CHUNKS}, \
                     with {v4} IPv4 and {v6} IPv6 routes still to replay"
                ),
            )?;
            if v4 == 0 || v6 == 0 {
                return Err(
                    "nothing was left to replay in a family when replay_timeout started the \
                     session: the timeout cut no replay short"
                        .into(),
                );
            }
        }
        ctx.step("outage-replay", part.clone()).await?;
    }
    if opened.is_none() {
        return Err(
            "the replay ended before replay_timeout started the session: nothing was slow".into(),
        );
    }
    if matches!(ctx.opts.mutant, Some(Mutant::NoCompleteReplay(_))) {
        ctx.driver
            .note("outage", "lab mutant: no CompleteReplay after the replay")?;
    } else {
        let outcome = ctx.driver.complete_replay("outage-complete").await?;
        if outcome != "TimedOut" {
            return Err(format!(
                "outage: CompleteReplay answered {outcome}, not TimedOut: the timeout did not release the session"
            ));
        }
    }
    ctx.wait_session(120.0).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_step(n4, n6, 1, 0) {
        ctx.step("after-outage", reqs).await?;
    }
    Ok(())
}

async fn policy(ctx: &mut Ctx<'_>, accept_again: bool) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 400);
    bulk(ctx, n4, n6).await?;
    ctx.gap().await;
    ctx.driver.set_export("reject", false).await?;
    ctx.gap().await;
    // Changes while the policy rejects: none may reach the router.
    for f in Family::ALL {
        let n = if f == Family::Ipv4 { n4 } else { n6 };
        let mut reqs: Vec<Req> = (0..10.min(n)).map(|i| Req::Withdraw(large(f, i))).collect();
        reqs.extend((10..20.min(n)).map(|i| Req::Announce(large(f, i), attrs(i, 1))));
        reqs.extend((n..n + 10).map(|i| Req::Announce(large(f, i), attrs(i, 0))));
        ctx.step("while-rejected", reqs).await?;
    }
    if accept_again {
        ctx.gap().await;
        ctx.driver.set_export("accept", true).await?;
        ctx.gap().await;
        for f in Family::ALL {
            ctx.step(
                "after-accept",
                vec![
                    Req::Announce(large(f, 30), attrs(30, 2)),
                    Req::Withdraw(large(f, 31)),
                ],
            )
            .await?;
        }
    }
    Ok(())
}

/// Changes to the load prefixes `0..n` of each family, version `v`: every
/// fifth withdrawn, every fifth changed, and one new prefix past `n`.
fn churn_step(n4: usize, n6: usize, v: u16, offset: usize) -> Vec<(Family, Vec<Req>)> {
    [(Family::Ipv4, n4), (Family::Ipv6, n6)]
        .into_iter()
        .map(|(f, n)| {
            let mut reqs: Vec<Req> = (offset..n)
                .step_by(5)
                .take(20)
                .map(|i| Req::Withdraw(large(f, i)))
                .collect();
            reqs.extend(
                (offset + 1..n)
                    .step_by(5)
                    .take(20)
                    .map(|i| Req::Announce(large(f, i), attrs(i, v))),
            );
            let new = n + usize::from(v);
            reqs.push(Req::Announce(large(f, new), attrs(new, v)));
            (f, reqs)
        })
        .collect()
}

/// The removals of the table's own routes that the controller decides while
/// the speaker is down (`speaker-outage`, `host-loss`): each family's last
/// two.
fn removed_in_outage(n4: usize, n6: usize) -> Vec<Req> {
    [(Family::Ipv4, n4), (Family::Ipv6, n6)]
        .into_iter()
        .flat_map(|(f, n)| [n - 1, n - 2].map(|i| Req::Withdraw(large(f, i))))
        .collect()
}

/// `churn_step` once the speaker is back, clear of `removed_in_outage`: it
/// changes only `0..n - 2`, and its new prefix is `large(f, n + 1)`. The
/// router drops a route removed in the outage without an UPDATE, at the next
/// session's End-of-RIB (RFC 4724 §4.2) or with the old session, and only
/// the table read at the end of the run shows that it did. Announcing the
/// prefix again before that read would hide a route the router had kept
/// (`judge.latency.session_end`: "unconfirmed").
fn churn_after_outage(n4: usize, n6: usize) -> Vec<(Family, Vec<Req>)> {
    churn_step(n4 - 2, n6 - 2, 3, 0)
}

/// A table, then the link cut for a sixth of the negotiated hold time
/// (`long`: the hold time plus 15 s), with two rounds of changes inside the
/// cut, then changes after it.
///
/// Why a sixth: the session must survive the short cut. The router's hold
/// timer last restarted at most a keepalive interval (a third of the hold
/// time, RFC 4271 §10's suggested ratio, which ironbgpd and FRR use) before
/// the cut, and after the restore TCP resumes at its next retransmission,
/// which its exponential backoff puts no later than the cut's length again.
/// So the router hears nothing for at most hold/3 + 2 × cut = 2/3 of the
/// hold time.
async fn partition(ctx: &mut Ctx<'_>, long: bool) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let hold = ctx.hold_time().await?;
    let overrun = matches!(ctx.opts.mutant, Some(Mutant::PartitionOverrun(_)));
    let cut = if long || overrun {
        hold + 15.0
    } else {
        hold / 6.0
    };
    // Two routes per family whose lifetime ends inside the cut: the
    // controller withdraws each when its time is up (#283: an expiry inside
    // the outage).
    let expiring: Vec<Req> = Family::ALL
        .iter()
        .flat_map(|f| (0..2).map(move |i| Req::Announce(small(*f, 900 + i), attrs(900 + i, 0))))
        .collect();
    let expired: Vec<Req> = expiring.iter().map(|r| Req::Withdraw(r.prefix())).collect();
    ctx.step("expiring", expiring).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    ctx.driver.note(
        "cut",
        &format!("hold time {hold} s; cutting the link for {cut} s"),
    )?;
    ctx.cut_link("cut").await?;
    let start = now();
    for (k, at) in [(1u16, 1.0), (2, cut / 2.0)] {
        let wait = start + at - now();
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        for (_, reqs) in churn_step(n4, n6, k, usize::from(k)) {
            ctx.step("while-cut", reqs).await?;
        }
        if k == 2 {
            ctx.step("expiry-while-cut", expired.clone()).await?;
        }
    }
    let wait = start + cut - now();
    if wait > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }
    if long {
        // Both hold timers have expired: what the router kept meanwhile.
        ctx.read_outage("cut").await?;
    }
    ctx.restore_link("restore").await?;
    if long {
        // Both hold timers expired inside the cut: the session is gone, and
        // a new one must come up.
        ctx.sessions += 1;
        ctx.wait_session(300.0).await?;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_step(n4, n6, 3, 3) {
        ctx.step("after-restore", reqs).await?;
    }
    Ok(())
}

/// A table and churn; the router's BGP process restarts; churn while it
/// comes back and after.
async fn router_restart(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-restart").await?;
    ctx.driver
        .note("router-restart", "the router's BGP process restarts")?;
    ctx.router.restart_bgp().await?;
    ctx.sessions += 1;
    soak(ctx, &mut rng, n4, n6, 3.0, "during-restart").await?;
    ctx.wait_session(300.0).await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-restart").await
}

/// A table and churn; the controller restarts. The new controller reads
/// what the daemon originates (it must be the table the old one asked
/// for), then sends every route it wants again, unchanged, and withdraws
/// every prefix it has ever withdrawn, all already absent. None of it may
/// reach the router (RFC 4271 §9.2: "SHOULD NOT advertise ... the same BGP
/// route as was previously advertised"; `judge.churn`).
async fn controller_restart(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    for (_, reqs) in churn_step(n4, n6, 1, 0) {
        ctx.step("before-restart", reqs).await?;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    ctx.driver.note(
        "controller-restart",
        "the controller's connection is dropped; a new one reconciles",
    )?;
    ctx.driver.reconnect()?;
    let held = ctx.driver.list_originated().await?;
    let wanted: std::collections::BTreeSet<Net> = ctx.driver.wanted.keys().copied().collect();
    if held != wanted {
        return Err(format!(
            "after the controller restart the daemon originates {} route(s), the controller wanted {} ({} differ)",
            held.len(),
            wanted.len(),
            held.symmetric_difference(&wanted).count()
        ));
    }
    ctx.driver.replay("reconcile-announce").await?;
    let gone: Vec<Req> = churn_step(n4, n6, 1, 0)
        .into_iter()
        .flat_map(|(_, r)| r)
        .filter(|r| matches!(r, Req::Withdraw(_)))
        .collect();
    ctx.step("reconcile-withdraw", gone).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_step(n4, n6, 2, 2) {
        ctx.step("after-restart", reqs).await?;
    }
    Ok(())
}

/// ironbgpd killed under a table. While it is down (the new process holds
/// its sessions for the replay, ADR-019) the controller withdraws two routes
/// per family, two more reach their expiry (a controller's block lifetime:
/// it withdraws a block when its time is up, and the time is up during the
/// outage), and one new route is wanted. The new process is sent the
/// resulting table and, with Graceful Restart, `CompleteReplay`. The router
/// must end with exactly that table: with Graceful Restart it kept the old
/// routes stale, and End-of-RIB must take the four away (RFC 4724 §4.2);
/// without, it dropped everything at the kill and learns the new table.
///
/// `reconcile` (`outage-reconcile`): once the router reports the new session
/// Established, the controller asks for each of those removals again, one
/// `WithdrawOriginatedRoute` each (ADR-082: a single call goes ahead of a
/// pending batch), for prefixes the new process does not hold (ADR-103,
/// decision 4). Without it the controller only replays, and the router keeps
/// the four stale until End-of-RIB (ADR-103, "What a controller that only
/// replays gets").
async fn speaker_outage(ctx: &mut Ctx<'_>, reconcile: bool) -> Result<(), String> {
    // Seconds from origination to expiry: past the kill (3 s later) and
    // the new process's start.
    const LIFETIME: f64 = 8.0;
    let (n4, n6) = restart_sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    ctx.table_sent("bulk").await?;
    // The routes that expire: originated now, with a lifetime that ends
    // inside the outage.
    let mut expiring = Vec::new();
    for f in Family::ALL {
        let reqs: Vec<Req> = (0..2)
            .map(|i| Req::Announce(small(f, 900 + i), attrs(900 + i, 0)))
            .collect();
        expiring.extend(reqs.iter().map(Req::prefix));
        ctx.step("expiring", reqs).await?;
    }
    let expires_at = now() + LIFETIME;
    tokio::time::sleep(Duration::from_secs(3)).await;
    ctx.stop_daemon("outage", "KILL").await?;
    if now() >= expires_at {
        return Err(
            "the speaker was back before the routes' expiry: no expiry inside the outage".into(),
        );
    }
    let gone = removed_in_outage(n4, n6);
    let mut removed: Vec<Req> = gone.clone();
    removed.extend(expiring.iter().map(|p| Req::Withdraw(*p)));
    ctx.driver.decide("withdraw-in-outage", gone)?;
    tokio::time::sleep(Duration::from_secs_f64((expires_at - now()).max(0.0))).await;
    ctx.driver.decide(
        "expiry-in-outage",
        expiring.into_iter().map(Req::Withdraw).collect(),
    )?;
    ctx.driver.decide(
        "new-in-outage",
        Family::ALL
            .iter()
            .map(|f| Req::Announce(small(*f, 950), attrs(950, 0)))
            .collect(),
    )?;
    ctx.replay_after_restart("outage").await?;
    if reconcile {
        // As soon as the session is up: the stale copies are still at the
        // router until End-of-RIB.
        ctx.wait_session_every(120.0, Duration::from_millis(20))
            .await?;
        ctx.driver
            .apply_singly("reconcile-withdraw", removed)
            .await?;
    }
    ctx.wait_session(120.0).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_after_outage(n4, n6) {
        ctx.step("after-outage", reqs).await?;
    }
    Ok(())
}

/// Silences the speaker's side of the link, in the `netns` node's namespace,
/// which the speaker's container joins and which outlives it: every packet
/// leaving it is dropped (`XRd`: BGP alone, as `link_qdisc`, since the
/// management network also carries the controller's API). The router's
/// side is left as it is: it keeps sending, as to a host that has gone.
async fn silence_speaker(lab: &Lab, router: super::router::Kind, on: bool) -> Result<(), String> {
    let script = match (router, on) {
        (super::router::Kind::Xrd, true) => {
            "tc qdisc add dev eth0 root handle 1: prio && \
             tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dport 179 0xffff action drop && \
             tc filter add dev eth0 parent 1: protocol ip prio 2 u32 match ip sport 179 0xffff action drop"
        }
        (super::router::Kind::Xrd, false) => "tc qdisc del dev eth0 root",
        (super::router::Kind::Frr | super::router::Kind::Vjunos, true) => {
            "tc qdisc add dev eth1 root netem loss 100%"
        }
        (super::router::Kind::Frr | super::router::Kind::Vjunos, false) => {
            "tc qdisc del dev eth1 root"
        }
    };
    docker_exec(
        &lab.container("netns"),
        &["sh", "-c", script],
        Duration::from_secs(30),
    )
    .await
    .map(|_| ())
    .map_err(|e| format!("tc in the speaker's namespace: {e}"))
}

/// The `docker run` arguments that create `inspect`'s container again
/// (as containerlab created it: name, labels, network namespace, user,
/// privileges, entrypoint, environment, binds), with the bind of `/var/lib/ironbgpd`
/// pointed at `state`.
///
/// # Errors
///
/// When the inspection lacks a field the container needs.
pub fn recreate_args(
    inspect: &serde_json::Value,
    state: &std::path::Path,
) -> Result<Vec<String>, String> {
    let c = inspect
        .as_array()
        .and_then(|a| a.first())
        .unwrap_or(inspect);
    let cfg = &c["Config"];
    let host = &c["HostConfig"];
    let strs = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let name = c["Name"]
        .as_str()
        .ok_or("docker inspect: no Name")?
        .trim_start_matches('/');
    let image = cfg["Image"].as_str().ok_or("docker inspect: no image")?;
    let mut args: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), name.into()];
    let net = host["NetworkMode"]
        .as_str()
        .ok_or("docker inspect: no NetworkMode")?;
    if !net.starts_with("container:") {
        return Err(format!(
            "the speaker does not share the host node's namespace ({net})"
        ));
    }
    args.extend(["--network".into(), net.to_owned()]);
    // The topology's `user`: without it the image's own, which is not root
    // (#239), and the speaker's entrypoint could not address its link.
    if let Some(user) = cfg["User"].as_str().filter(|u| !u.is_empty()) {
        args.extend(["--user".into(), user.to_owned()]);
    }
    if host["Privileged"].as_bool() == Some(true) {
        args.push("--privileged".into());
    }
    for cap in strs(&host["CapAdd"]) {
        args.extend(["--cap-add".into(), cap]);
    }
    if let Some(labels) = cfg["Labels"].as_object() {
        for (k, v) in labels {
            args.extend([
                "--label".into(),
                format!("{k}={}", v.as_str().unwrap_or_default()),
            ]);
        }
    }
    for e in strs(&cfg["Env"]) {
        args.extend(["-e".into(), e]);
    }
    let mut state_bound = false;
    for b in strs(&host["Binds"]) {
        let mut parts = b.splitn(3, ':');
        let (src, dst) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        let _ = src;
        if dst == "/var/lib/ironbgpd" {
            state_bound = true;
            args.extend([
                "-v".into(),
                format!("{}:/var/lib/ironbgpd", state.display()),
            ]);
        } else {
            args.extend(["-v".into(), b.clone()]);
        }
    }
    if !state_bound {
        return Err("the speaker has no /var/lib/ironbgpd bind".into());
    }
    let entry = strs(&cfg["Entrypoint"]);
    let (first, rest) = entry.split_first().ok_or("docker inspect: no entrypoint")?;
    args.extend(["--entrypoint".into(), first.clone(), image.to_owned()]);
    args.extend(rest.iter().cloned());
    args.extend(strs(&cfg["Cmd"]));
    Ok(args)
}

/// The files of the speaker's state directory, as the host sees them.
fn state_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir).map_or_else(
        |e| vec![format!("unreadable: {e}")],
        |rd| {
            let mut v: Vec<String> = rd
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        },
    )
}

impl Ctx<'_> {
    /// The router's table, read until it holds exactly the controller's
    /// desired set as it stands (refused routes aside), or `timeout`
    /// seconds pass: when the first matching read began and ended.
    async fn table_installed(&self, timeout: f64) -> Result<Option<(f64, f64)>, String> {
        let expected = super::model::Expected::fold(&self.driver.entries);
        let deadline = now() + timeout;
        while now() < deadline {
            let a = now();
            if let Ok((ribs, _)) = self.router.read(None, "recovery").await {
                let b = now();
                let all = Family::ALL.iter().all(|f| {
                    let want: BTreeMap<Net, super::model::PeerRoute> = expected
                        .end(*f)
                        .into_iter()
                        .filter(|(p, _)| !super::model::refused(p))
                        .collect();
                    ribs.get(f)
                        .is_some_and(|r| r.routes == want && r.stale.is_empty())
                });
                if all {
                    return Ok(Some((a, b)));
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(None)
    }
}

/// The speaker's host lost and back (#283): see `Scenario::HostLoss`.
///
/// The host is the speaker's container: its processes and its filesystem
/// go, and only the state directory, a directory on the lab's host, stays.
/// Its network namespace belongs to the `netns` node, standing for the
/// host's NIC and the cable to a switch: the router's link stays up, as it
/// would behind a switch, and the speaker's TCP state is wiped while its
/// side is silent (`ss -K`), so the new container's kernel knows nothing of
/// the old connection, as after a reboot.
#[allow(clippy::too_many_lines)]
async fn host_loss(ctx: &mut Ctx<'_>) -> Result<(), String> {
    // Seconds from origination to expiry: past the loss (3 s later), well
    // before the host is back.
    const LIFETIME: f64 = 20.0;
    let (n4, n6) = restart_sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    ctx.table_sent("bulk").await?;
    let mut expiring = Vec::new();
    for f in Family::ALL {
        let reqs: Vec<Req> = (0..2)
            .map(|i| Req::Announce(small(f, 900 + i), attrs(900 + i, 0)))
            .collect();
        expiring.extend(reqs.iter().map(Req::prefix));
        ctx.step("expiring", reqs).await?;
    }
    let expires_at = now() + LIFETIME;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let hold = ctx.hold_time().await?;
    let down = hold + 15.0;
    let noisy = matches!(ctx.opts.mutant, Some(Mutant::HostLossNoisy(_)));
    let speaker = ctx.lab.container("speaker");
    let inspect = run("docker", &["inspect", &speaker], Duration::from_secs(30)).await?;
    if !inspect.success() {
        return Err(format!(
            "docker inspect {speaker}: {}",
            inspect.stderr.trim()
        ));
    }
    let inspect: serde_json::Value =
        serde_json::from_str(&inspect.stdout).map_err(|e| format!("docker inspect: {e}"))?;
    let old_container = inspect[0]["Id"].as_str().unwrap_or_default().to_owned();
    ctx.driver.note(
        "host-loss",
        &format!("hold time {hold} s; the speaker's host is lost for {down} s"),
    )?;
    if noisy {
        ctx.driver.note(
            "host-loss",
            "lab mutant: the container is destroyed without silencing its side first",
        )?;
    } else {
        silence_speaker(ctx.lab, ctx.router.kind, true).await?;
    }
    // Nothing the speaker sends crosses from here: not the speaker's time.
    ctx.driver.mark("host-loss", What::Link { up: false })?;
    let lost_at = now();
    if let Ok(o) = run("docker", &["logs", "-t", &speaker], Duration::from_secs(60)).await {
        ctx.lost_speaker_logs.push_str(&o.stdout);
        ctx.lost_speaker_logs.push_str(&o.stderr);
    }
    let rm = run("docker", &["rm", "-f", &speaker], Duration::from_secs(60)).await?;
    if !rm.success() {
        return Err(format!("docker rm {speaker}: {}", rm.stderr.trim()));
    }
    // The kernel's memory of the old connections goes with the host: abort
    // what is left of them (sockets the dying process closed, still sending
    // their FIN) while nothing can leave.
    if !noisy {
        docker_exec(
            &ctx.lab.container("netns"),
            &[
                "ss",
                "-K",
                "-t",
                "state",
                "all",
                "( sport = :179 or dport = :179 )",
            ],
            Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("ss -K in the speaker's namespace: {e}"))?;
    }
    let destroyed_at = now();
    ctx.driver.note(
        "host-loss",
        &format!("speaker container {old_container} destroyed"),
    )?;
    let gone = removed_in_outage(n4, n6);
    ctx.driver.decide("withdraw-in-outage", gone)?;
    tokio::time::sleep(Duration::from_secs_f64((expires_at - now()).max(0.0))).await;
    if now() >= lost_at + down {
        return Err("the routes' expiry came after the host was due back".into());
    }
    ctx.driver.decide(
        "expiry-in-outage",
        expiring.into_iter().map(Req::Withdraw).collect(),
    )?;
    ctx.driver.decide(
        "new-in-outage",
        Family::ALL
            .iter()
            .map(|f| Req::Announce(small(*f, 950), attrs(950, 0)))
            .collect(),
    )?;
    // The router's own view of the loss: poll it until the host is due back.
    // Only a successful read that shows the session down is a detection; a
    // failed read is noted and the polling goes on.
    let mut router_down_at = None;
    while now() < lost_at + down {
        if router_down_at.is_none() {
            let t = now();
            let read = ctx.router.summary().await;
            match super::router::reports_down(&read) {
                Some(true) => {
                    router_down_at = Some(t);
                    ctx.driver
                        .note("host-loss", "router: the session no longer Established")?;
                }
                Some(false) => {}
                None => ctx.driver.note(
                    "host-loss",
                    &format!(
                        "router: read failed, not taken as detection: {}",
                        read.err().unwrap_or_default()
                    ),
                )?,
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // The host comes back: the path first, then the new container. From
    // here the router's segments reach a namespace with no socket, whose
    // kernel answers with a RST: `judge.host_loss`'s silent window ends now,
    // before the unsilencing, not when the container is requested.
    let path_back_at = now();
    ctx.driver.mark("host-back", What::Link { up: true })?;
    if !noisy {
        silence_speaker(ctx.lab, ctx.router.kind, false).await?;
    }
    let mut state = ctx.run_dir.join("speaker-state");
    if matches!(ctx.opts.mutant, Some(Mutant::HostLossFreshState(_))) {
        state = ctx.run_dir.join("speaker-state-fresh");
        std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
        ctx.driver.note(
            "host-back",
            "lab mutant: the new container gets a new, empty state directory",
        )?;
    }
    let files = state_files(&state);
    let args = recreate_args(&inspect, &state)?;
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    // Back from the moment the container is asked for: its entrypoint can
    // start ironbgpd before `docker run` returns.
    let back_at = now();
    let created = run("docker", &words, Duration::from_secs(120)).await?;
    if !created.success() {
        return Err(format!(
            "docker run (the new host): {}",
            created.stderr.trim()
        ));
    }
    let new_container = created.stdout.trim().to_owned();
    ctx.driver.note(
        "host-back",
        &format!("speaker container {new_container} created; state directory held {files:?}"),
    )?;
    let deadline = now() + 60.0;
    while ctx.speaker_starts().await? == 0 {
        if now() > deadline {
            return Err("ironbgpd did not start in the new container within 60 s".into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    ctx.starts += 1;
    ctx.sessions += 1;
    ctx.driver.reconnect()?;
    ctx.driver.wait_api_empty(60.0).await?;
    ctx.replay_after_restart("host-back").await?;
    let outage_read = ctx.outage_reads.last().map(|(t, ribs)| {
        (
            *t,
            ribs.values().map(|r| r.routes.len()).sum::<usize>(),
            ribs.values().map(|r| r.stale.len()).sum::<usize>(),
        )
    });
    ctx.wait_session(300.0).await?;
    let table_at = ctx.table_installed(ctx.opts.latency_limit).await?;
    ctx.driver.note(
        "host-back",
        &match table_at {
            Some((a, b)) => format!("router holds the desired table: read {a:.3} to {b:.3}"),
            None => "router did not hold the desired table within the latency limit".into(),
        },
    )?;
    ctx.host_loss = Some(super::recovery::HostLoss {
        lost_at,
        destroyed_at,
        back_at,
        path_back_at: Some(path_back_at),
        old_container,
        new_container,
        state_files: files,
        outage_read,
        table_at,
        hold,
        router_down_at,
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_after_outage(n4, n6) {
        ctx.step("after-host-loss", reqs).await?;
    }
    Ok(())
}

/// The router given the wrong AS, then corrected (#164): see
/// `Scenario::CorrectedPeer`.
async fn corrected_peer(ctx: &mut Ctx<'_>) -> Result<(), String> {
    // Seconds the router claims the wrong AS: long enough for several
    // refused retries (ADR-023's hold doubles from 1 s: retries about 1, 3,
    // 7, 15 and 31 s after the reset).
    const WRONG_S: f64 = 30.0;
    // Seconds the harness waits for the session after the correction: three
    // times ADR-023's longest hold (60 s), so the speaker's next retry, and
    // the dial it makes, come well inside it. A session that does not come
    // by then is judged absent (`judge.corrected_peer`), not an error of
    // the harness.
    const WINDOW_S: f64 = 180.0;
    let (n4, n6) = sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    ctx.driver.note(
        "wrong-as",
        &format!(
            "router: its OPEN claims AS {} (local-as on the neighbour)",
            super::router::WRONG_AS
        ),
    )?;
    ctx.router.wrong_peer_as(true).await?;
    let wrong_at = now();
    for (k, at) in [(1u16, 5.0), (2, 15.0)] {
        let wait = wrong_at + at - now();
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        for (_, reqs) in churn_step(n4, n6, k, usize::from(k)) {
            ctx.step("while-refused", reqs).await?;
        }
    }
    let wait = wrong_at + WRONG_S - now();
    if wait > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }
    if ctx.router.established().await {
        return Err("the session is Established with the wrong AS: nothing was refused".into());
    }
    ctx.driver.note(
        "corrected",
        "router: the wrong AS removed; ironbgpd left alone",
    )?;
    // The boundary is taken before the router is corrected: a retry that
    // lands while the command is still returning is after the correction.
    let corrected_at = now();
    ctx.router.wrong_peer_as(false).await?;
    // The session the misconfiguration ended is over; one more must come.
    ctx.sessions += 1;
    let up = ctx.wait_session(WINDOW_S).await.is_ok();
    let table_at = if up {
        ctx.table_installed(ctx.opts.latency_limit).await?
    } else {
        None
    };
    ctx.driver.note(
        "corrected",
        &match (up, table_at) {
            (false, _) => format!("no session within {WINDOW_S} s of the correction"),
            (true, Some((a, b))) => {
                format!("session up; router holds the desired table: read {a:.3} to {b:.3}")
            }
            (true, None) => "session up; the router never held the desired table".into(),
        },
    )?;
    ctx.corrected = Some(super::corrected::Corrected {
        wrong_at,
        corrected_at,
        window_s: WINDOW_S,
        table_at,
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_step(n4, n6, 3, 3) {
        ctx.step("after-correction", reqs).await?;
    }
    Ok(())
}

/// The same requests more than once: each announcement again in one call
/// and singly; each withdrawal again in one call and singly; a withdrawal
/// of prefixes never announced, twice. Only the first of each may reach the
/// router (`judge.churn`).
async fn duplicates(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let n = 40;
    for f in Family::ALL {
        let reqs: Vec<Req> = (0..n)
            .map(|i| Req::Announce(small(f, i), attrs(i, 0)))
            .collect();
        ctx.step("announce", reqs.clone()).await?;
        ctx.gap().await;
        ctx.step("announce-again", reqs.clone()).await?;
        for r in reqs.into_iter().take(5) {
            ctx.step("announce-again-singly", vec![r]).await?;
        }
    }
    ctx.gap().await;
    for f in Family::ALL {
        let reqs: Vec<Req> = (0..n)
            .step_by(2)
            .map(|i| Req::Withdraw(small(f, i)))
            .collect();
        ctx.step("withdraw", reqs.clone()).await?;
        ctx.gap().await;
        ctx.step("withdraw-again", reqs.clone()).await?;
        for r in reqs.into_iter().take(5) {
            ctx.step("withdraw-again-singly", vec![r]).await?;
        }
        let never: Vec<Req> = (500..510).map(|i| Req::Withdraw(small(f, i))).collect();
        ctx.step("withdraw-never-announced", never.clone()).await?;
        ctx.step("withdraw-never-announced", never).await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        // A change, then the changed route again.
        let reqs: Vec<Req> = (1..n)
            .step_by(4)
            .map(|i| Req::Announce(small(f, i), attrs(i, 1)))
            .collect();
        ctx.step("change", reqs.clone()).await?;
        ctx.gap().await;
        ctx.step("change-again", reqs).await?;
    }
    Ok(())
}

/// The controller's call cut before a batch (between two: the first
/// applied, the connection dropped, the second sent on a new one) and after
/// one (the daemon holds the whole batch; the answer is never read, so the
/// controller sends the batch again), for an announce batch and a withdraw
/// batch. A cut that did not land where it claims fails the run
/// (`harness.driver`).
async fn cuts(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 20_000);
    let table = |v4: std::ops::Range<usize>, v6: std::ops::Range<usize>, v: u16| -> Vec<Req> {
        let mut r: Vec<Req> = v4
            .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, v)))
            .collect();
        r.extend(v6.map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, v))));
        r
    };
    // Before: two batches, the connection dropped between them.
    ctx.step("before-1", table(0..n4 / 2, 0..n6 / 2, 0)).await?;
    ctx.driver.note(
        "before",
        "the controller's connection is dropped between batches",
    )?;
    ctx.driver.reconnect()?;
    let mut second: Vec<Req> = (n4 / 2..n4)
        .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, 0)))
        .collect();
    second.extend((n6 / 2..n6).map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, 0))));
    ctx.step("before-2", second).await?;
    ctx.gap().await;
    // After: new prefixes in each family, from the end of its table, cut
    // once all are held.
    let (x4, x6) = after_batch_ranges(n4, n6);
    let extra = table(x4, x6, 0);
    let cut = ctx
        .driver
        .apply_cut("after-announce", extra.clone(), true)
        .await?;
    cut_after_batch("announce", cut, true)?;
    ctx.gap().await;
    let wd: Vec<Req> = extra.iter().map(|r| Req::Withdraw(r.prefix())).collect();
    let cut = ctx.driver.apply_cut("after-withdraw", wd, true).await?;
    cut_after_batch("withdraw", cut, false)?;
    ctx.gap().await;
    for k in 0..2u16 {
        for f in Family::ALL {
            ctx.step(
                "after",
                vec![Req::Announce(large(f, 7 + usize::from(k)), attrs(7, k + 1))],
            )
            .await?;
        }
        ctx.gap().await;
    }
    Ok(())
}

/// The new prefixes of the after-batch cuts, per family: a quarter of the
/// family's table, from its end, and at least one, so that every family is
/// in each cut and the call has something to cut (an empty batch answers at
/// once, and the cut would find it finished).
fn after_batch_ranges(n4: usize, n6: usize) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    (n4..n4 + (n4 / 4).max(1), n6..n6 + (n6 / 4).max(1))
}

/// The cut must have found the daemon holding the whole batch.
fn cut_after_batch(phase: &str, cut: Cut, announce: bool) -> Result<(), String> {
    if cut.whole(announce) {
        Ok(())
    } else {
        Err(format!(
            "cuts: the {phase} batch was not whole when the call was cut ({cut:?})"
        ))
    }
}

/// The scenarios `--scenario` names, in order: `all` is every one the
/// router can run but the limits, and `limits` is those; naming one it cannot is an error.
///
/// # Errors
///
/// An unknown name, or one the router cannot run.
pub fn select(names: &[String], router: super::router::Kind) -> Result<Vec<Scenario>, String> {
    let mut out = Vec::new();
    for n in names {
        if n == "all" {
            out.extend(Scenario::ALL.into_iter().filter(|s| s.runs_on(router)));
        } else if n == "limits" {
            out.extend(Scenario::LIMITS.into_iter().filter(|s| s.runs_on(router)));
        } else if n == "restarts" {
            out.extend(Scenario::RESTARTS);
        } else {
            let s = Scenario::from_str(n, true).map_err(|e| format!("--scenario {n}: {e}"))?;
            if !s.runs_on(router) {
                return Err(format!("--scenario {n}: not with --router {router:?}"));
            }
            out.push(s);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A container containerlab made, as `docker inspect` shows it: the
    /// new host is the same container but for the state directory, which
    /// the fresh-state control replaces.
    #[test]
    fn the_new_host_is_the_old_container_again() {
        let inspect = serde_json::json!([{
            "Id": "abc",
            "Name": "/clab-x-speaker",
            "Config": {
                "Image": "ironbgp-lab:t",
                "User": "0",
                "Entrypoint": ["sh", "/lab/entrypoint.sh"],
                "Cmd": null,
                "Env": ["RUST_LOG=info", "IRONBGP_LAB_MUTANT="],
                "Labels": {"containerlab": "x", "clab-node-name": "speaker"}
            },
            "HostConfig": {
                "NetworkMode": "container:def",
                "Privileged": true,
                "CapAdd": null,
                "Binds": [
                    "/lab/e.sh:/lab/entrypoint.sh:ro",
                    "/runs/x/speaker-state:/var/lib/ironbgpd"
                ]
            }
        }]);
        let a = recreate_args(&inspect, std::path::Path::new("/runs/x/fresh")).unwrap();
        let line = a.join(" ");
        assert!(
            line.starts_with(
                "run -d --name clab-x-speaker --network container:def --user 0 --privileged"
            ),
            "{line}"
        );
        assert!(line.contains("--label containerlab=x"), "{line}");
        assert!(line.contains("-e RUST_LOG=info"), "{line}");
        assert!(
            line.contains("-v /lab/e.sh:/lab/entrypoint.sh:ro"),
            "{line}"
        );
        assert!(
            line.contains("-v /runs/x/fresh:/var/lib/ironbgpd"),
            "{line}"
        );
        assert!(!line.contains("speaker-state"), "{line}");
        assert!(
            line.ends_with("--entrypoint sh ironbgp-lab:t /lab/entrypoint.sh"),
            "{line}"
        );
        // A speaker in a namespace of its own, or without the state bind,
        // cannot be a host lost and back.
        let mut own = inspect.clone();
        own[0]["HostConfig"]["NetworkMode"] = "bridge".into();
        assert!(recreate_args(&own, std::path::Path::new("/s")).is_err());
        let mut unbound = inspect;
        unbound[0]["HostConfig"]["Binds"] = serde_json::json!(["/a:/b"]);
        assert!(recreate_args(&unbound, std::path::Path::new("/s")).is_err());
    }

    /// Every scenario runs at both routers: the partitions cut BGP alone at
    /// `XRd` (`link_qdisc`), the whole link at FRR. In the library so that
    /// the normal test run has it (the binary target is not tested).
    #[test]
    fn all_is_every_scenario_at_both_routers() {
        use super::super::router::Kind;
        let all = ["all".to_owned()];
        let frr = select(&all, Kind::Frr).unwrap();
        let xrd = select(&all, Kind::Xrd).unwrap();
        assert_eq!(frr.len(), Scenario::ALL.len());
        assert_eq!(xrd, frr);
        assert!(xrd.iter().any(|s| s.partition()));
        assert!(select(&["partition-short".to_owned()], Kind::Xrd).is_ok());
        assert!(select(&["partition-long".to_owned()], Kind::Frr).is_ok());
        assert!(select(&["nonsense".to_owned()], Kind::Frr).is_err());
        // The limits, where the router has the action.
        let limits = ["limits".to_owned()];
        assert_eq!(select(&limits, Kind::Frr).unwrap().len(), 5);
        assert_eq!(select(&limits, Kind::Xrd).unwrap().len(), 6);
        assert_eq!(select(&limits, Kind::Vjunos).unwrap().len(), 7);
        assert!(select(&["limit-hide".to_owned()], Kind::Xrd).is_err());
    }

    /// The restarts that try a Graceful Restart setting run by name or as
    /// `restarts`, never in `all`, and say what they change: the judge's
    /// model of the Forwarding State bit follows the scenario's settings.
    #[test]
    fn the_setting_restarts_are_their_own_group() {
        use super::super::router::Kind;
        let all = select(&["all".to_owned()], Kind::Frr).unwrap();
        let restarts = select(&["restarts".to_owned()], Kind::Frr).unwrap();
        assert_eq!(restarts, Scenario::RESTARTS);
        assert!(restarts.iter().all(|s| !all.contains(s)));
        assert!(
            restarts
                .iter()
                .all(|s| s.needs_graceful_restart() && s.ends_sessions())
        );
        assert!(!Scenario::Restart.needs_graceful_restart());
        assert!(!Scenario::WithdrawStop.replay_f());
        assert!(!Scenario::RetainNoF.replay_f());
        assert!(Scenario::SlowReplay.replay_f());
        assert!(Scenario::SpeakerOutage.replay_f());
        assert!(
            Scenario::WithdrawStop
                .gr_settings()
                .contains(&("shutdown_mode", "\"withdraw\""))
        );
    }

    /// A mutant's settings go on top of the scenario's: `gr-unexpected-f`
    /// puts back what `retain-no-f` takes out.
    #[test]
    fn a_mutant_setting_overrides_the_scenario_setting() {
        use super::super::run::{gr_speaker_config, set_setting, set_setting_noted};
        let common = "[daemon]\nlocal_as = 64496\n\n[[peers]]\n";
        let mut c = gr_speaker_config(common).unwrap();
        for (k, v) in Scenario::RetainNoF.gr_settings() {
            c = set_setting_noted(&c, k, v, "scenario retain-no-f");
        }
        assert!(c.contains("forwarding_state_after_crash = false # scenario retain-no-f"));
        for (k, v) in Mutant::GrUnexpectedF(1).speaker_settings() {
            c = set_setting(&c, k, v);
        }
        assert!(
            c.contains("forwarding_state_after_crash = \"replay\" # lab mutant"),
            "{c}"
        );
        assert_eq!(c.matches("forwarding_state_after_crash").count(), 1, "{c}");
    }

    /// Codex review of #603: with tables of fewer than four routes a
    /// quarter is none, and the after-batch cuts had an empty batch.
    #[test]
    fn after_batch_cuts_have_new_prefixes_in_both_families() {
        for (n4, n6) in [(1, 1), (3, 200), (20_000, 5_000), (100, 200)] {
            let (x4, x6) = after_batch_ranges(n4, n6);
            assert_eq!((x4.start, x6.start), (n4, n6));
            assert!(!x4.is_empty() && !x6.is_empty(), "{n4}/{n6}");
        }
        assert_eq!(
            after_batch_ranges(20_000, 5_000),
            (20_000..25_000, 5_000..6_250)
        );
    }

    #[test]
    fn the_hold_time_is_read_from_xr() {
        let out = "  Last Received Message: KeepAlive\n  Hold time is 90, keepalive interval is 30 seconds\n  Configured hold time: 180, keepalive: 60, min acceptable hold time: 3\n";
        assert_eq!(parse_xr_hold(out), Ok(90.0));
        assert!(parse_xr_hold("  Configured hold time: 180, keepalive: 60\n").is_err());
    }

    #[test]
    fn the_hold_time_is_read_from_frr() {
        let j = r#"{"198.51.100.2":{"bgpState":"Established","bgpTimerHoldTimeMsecs":90000,"bgpTimerKeepAliveIntervalMsecs":30000}}"#;
        assert_eq!(parse_hold_ms(j), Ok(90_000.0));
        assert!(parse_hold_ms("{}").is_err());
        assert!(parse_hold_ms(r#"{"198.51.100.2":{"bgpTimerHoldTimeMsecs":0}}"#).is_err());
    }

    #[test]
    fn restart_routes_size_only_the_restart_scenarios_within_the_pool() {
        for s in [Scenario::Restart, Scenario::RetainNoF, Scenario::HostLoss] {
            assert!(check_restart_routes(s, 2_900_000, None).is_ok(), "{s:?}");
            // 100.64.0.0/10 holds 4,194,304; churn names a few past the table.
            assert!(check_restart_routes(s, 4_194_304, None).is_err(), "{s:?}");
        }
        // host-loss withdraws the table's last two while the speaker is down.
        assert!(check_restart_routes(Scenario::HostLoss, 1, None).is_err());
        let e = check_restart_routes(Scenario::Load, 500_000, None).unwrap_err();
        assert!(e.contains("only the restart scenarios"), "{e}");
    }

    /// However small the table, both families have routes left for the last
    /// step, so the timeout (at 60 of the 90 s) always finds the replay
    /// unfinished; and the steps are even, in order, and the whole table.
    #[test]
    fn a_slow_replay_has_routes_left_until_its_last_step() {
        for n in (1..=100_usize).chain([500, 2000, 2011]) {
            let n6 = n.div_ceil(4);
            let mut wanted = BTreeMap::new();
            for (f, n) in [(Family::Ipv4, n), (Family::Ipv6, n6)] {
                wanted.extend((0..n).map(|i| (large(f, i), attrs(i, 0))));
            }
            let parts = slow_parts(&wanted);
            assert_eq!(parts.len(), SLOW_CHUNKS);
            for (f, n) in [(Family::Ipv4, n), (Family::Ipv6, n6)] {
                let of = |p: &[Req]| -> Vec<Net> {
                    p.iter()
                        .map(Req::prefix)
                        .filter(|p| p.family() == f)
                        .collect()
                };
                let sizes: Vec<usize> = parts.iter().map(|p| of(p).len()).collect();
                assert!(sizes[SLOW_CHUNKS - 1] > 0, "{n} {f:?}: {sizes:?}");
                let (least, most) = (sizes.iter().min(), sizes.iter().max());
                assert!(most.unwrap() - least.unwrap() <= 1, "{n} {f:?}: {sizes:?}");
                let all: Vec<Net> = parts.iter().flat_map(|p| of(p)).collect();
                let want: Vec<Net> = wanted.keys().copied().filter(|p| p.family() == f).collect();
                assert_eq!(all, want, "{n} {f:?}");
            }
        }
    }

    #[test]
    fn churn_steps_never_name_a_prefix_twice() {
        for v in 0..4 {
            for (_, reqs) in churn_step(2000, 500, v, usize::from(v)) {
                let mut seen = std::collections::HashSet::new();
                assert!(reqs.iter().all(|r| seen.insert(r.prefix())));
            }
        }
    }

    /// A route removed during the outage leaves the router without an UPDATE,
    /// so only the table read at the end confirms it: nothing after the
    /// outage may ask for its prefix again. From the smallest table the
    /// scenarios accept; past `churn_step`'s 100 prefixes the size no longer
    /// matters.
    #[test]
    fn churn_after_an_outage_leaves_the_outages_removals_alone() {
        for n4 in 2..=120 {
            for n6 in [2, 3, n4, 500] {
                let removed: Vec<Net> = removed_in_outage(n4, n6).iter().map(Req::prefix).collect();
                assert_eq!(removed.len(), 4);
                for (f, reqs) in churn_after_outage(n4, n6) {
                    let n = if f == Family::Ipv4 { n4 } else { n6 };
                    for r in &reqs {
                        assert!(!removed.contains(&r.prefix()), "{n} {f:?}: {r:?}");
                    }
                    // Still a new route, one the table never held.
                    let fresh = |r: &Req| (0..n).all(|i| large(f, i) != r.prefix());
                    let new = reqs.iter().filter(|r| fresh(r)).count();
                    assert_eq!(new, 1, "{n} {f:?}");
                }
            }
        }
    }

    /// The pool holds 2^22 IPv4 /32s; the table and the new prefixes of its
    /// three bursts (2% each) must fit: n + 3 * (n / 50) <= 4,194,304 gives
    /// n <= 3,956,893 (worked by hand: 3,956,893 + 3 * 79,137 = 4,194,304).
    /// Codex on #615: `host-loss --routes-v6 1` (or `--routes 4`, whose
    /// default IPv6 table is one route) reached `n - 2` with n = 1 after the
    /// speaker was destroyed. Both outage scenarios withdraw the last two
    /// routes of each family, so each family needs two.
    #[test]
    fn outage_scenarios_need_two_routes_per_family() {
        for s in [Scenario::HostLoss, Scenario::SpeakerOutage] {
            let e = check_sizes(s, 1000, Some(1)).unwrap_err();
            assert!(e.contains("ipv6") && e.contains("at least 2"), "{e}");
            assert!(
                check_sizes(s, 4, None).is_err(),
                "{s:?}: 4 / 4 = 1 IPv6 route"
            );
            assert!(check_sizes(s, 1, Some(2)).is_err(), "{s:?}: one IPv4 route");
            assert!(check_sizes(s, 8, None).is_ok(), "{s:?}: two of each");
            assert!(check_sizes(s, 2, Some(2)).is_ok(), "{s:?}: two of each");
        }
        // Scenarios that index no further back than `n - 1` run on one.
        assert!(check_sizes(Scenario::Flap, 1, Some(1)).is_ok());
    }

    #[test]
    fn load_sizes_past_the_pool_are_rejected_before_deployment() {
        assert!(check_sizes(Scenario::Load, 3_956_893, None).is_ok());
        let e = check_sizes(Scenario::Load, 3_956_894, None).unwrap_err();
        assert!(e.contains("at most 3956893"), "{e}");
        // The size the review found aborting mid-run.
        assert!(check_sizes(Scenario::Load, 4_194_304, None).is_err());
        assert!(check_sizes(Scenario::Load, 2_900_000, None).is_ok());
        // IPv6 has its own pool, and its own option.
        assert!(check_sizes(Scenario::Load, 1000, Some(1 << 30)).is_err());
        // Other scenarios cap their own sizes.
        assert!(check_sizes(Scenario::Flap, 4_194_304, None).is_ok());
        // At the largest accepted size, the last burst prefix still exists
        // (`Net::nth` asserts it does).
        let n = 3_956_893;
        let b = n / 50;
        let _ = large(Family::Ipv4, n + 2 * b + (b - 1));
    }

    #[test]
    fn pools_stay_in_their_ranges_and_out_of_the_refused_ones() {
        for f in Family::ALL {
            for i in [0, 1, 200, 1100, 32_767] {
                assert!(
                    !super::super::model::refused(&small(f, i)),
                    "{}",
                    small(f, i)
                );
            }
            assert!(super::super::model::refused(&refused_prefix(f, 3)));
        }
        assert_eq!(
            large(Family::Ipv4, 2_900_000).to_string(),
            "100.108.64.32/32"
        );
        assert!(net("100.64.0.0/10").covers(&large(Family::Ipv4, 4_194_303)));
    }

    #[test]
    fn the_generator_repeats_with_its_seed() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        assert_eq!(
            (0..5).map(|_| a.next_u64()).collect::<Vec<_>>(),
            (0..5).map(|_| b.next_u64()).collect::<Vec<_>>()
        );
    }
}
