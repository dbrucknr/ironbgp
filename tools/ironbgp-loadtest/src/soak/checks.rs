//! The run's assertions and their verdict.
//!
//! A required check that never ran is not a pass: a run in which any is
//! [`Status::NotRun`] fails. Behaviour that waits on another issue is a
//! [`Hook`], reported as skipped, expected-fail or unexpectedly passing.

use std::{collections::BTreeMap, time::Duration};

use super::{
    hooks::{self, Requirements},
    procstat::Sample,
    rng::Rng,
    table::Diff,
};

/// A required assertion against today's daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Check {
    DownstreamMissing,
    DownstreamStale,
    DownstreamAttributes,
    AnnounceLatency,
    WithdrawLatency,
    ReadvertisementLatency,
    ForbiddenRoutes,
    ExportRejectSilent,
    KeepaliveSpacing,
    NoUnexpectedReset,
    WireDecode,
    DaemonAlive,
    RssBounded,
    FdBounded,
    ThreadsBounded,
    SourceResetRecovery,
    ObserverResetRecovery,
    DaemonRestartReplay,
    TreatAsWithdraw,
    HeaderErrorRecovery,
    RpkiRevalidation,
    ControllerMissedEvents,
    ControllerAmbiguousRpc,
    SlowPeerHeld,
    SlowPeerRecovery,
}

impl Check {
    pub const ALL: [Self; 25] = [
        Self::DownstreamMissing,
        Self::DownstreamStale,
        Self::DownstreamAttributes,
        Self::AnnounceLatency,
        Self::WithdrawLatency,
        Self::ReadvertisementLatency,
        Self::ForbiddenRoutes,
        Self::ExportRejectSilent,
        Self::KeepaliveSpacing,
        Self::NoUnexpectedReset,
        Self::WireDecode,
        Self::DaemonAlive,
        Self::RssBounded,
        Self::FdBounded,
        Self::ThreadsBounded,
        Self::SourceResetRecovery,
        Self::ObserverResetRecovery,
        Self::DaemonRestartReplay,
        Self::TreatAsWithdraw,
        Self::HeaderErrorRecovery,
        Self::RpkiRevalidation,
        Self::ControllerMissedEvents,
        Self::ControllerAmbiguousRpc,
        Self::SlowPeerHeld,
        Self::SlowPeerRecovery,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::DownstreamMissing => "downstream-no-missing-routes",
            Self::DownstreamStale => "downstream-no-stale-routes",
            Self::DownstreamAttributes => "downstream-attributes-match",
            Self::AnnounceLatency => "announce-latency-bounded",
            Self::WithdrawLatency => "withdraw-latency-bounded",
            Self::ReadvertisementLatency => "readvertisement-within-mrai-bound",
            Self::ForbiddenRoutes => "rejected-routes-never-advertised",
            Self::ExportRejectSilent => "export-reject-peers-sent-nothing",
            Self::KeepaliveSpacing => "healthy-peer-silence-bounded",
            Self::NoUnexpectedReset => "no-unexpected-session-reset",
            Self::WireDecode => "daemon-messages-well-formed",
            Self::DaemonAlive => "daemon-stays-running",
            Self::RssBounded => "rss-bounded",
            Self::FdBounded => "open-descriptors-bounded",
            Self::ThreadsBounded => "threads-bounded",
            Self::SourceResetRecovery => "recovery-source-reset",
            Self::ObserverResetRecovery => "recovery-observer-reset",
            Self::DaemonRestartReplay => "recovery-daemon-restart-full-replay",
            Self::TreatAsWithdraw => "malformed-update-treat-as-withdraw",
            Self::HeaderErrorRecovery => "malformed-header-reset-and-recovery",
            Self::RpkiRevalidation => "rpki-change-revalidates",
            Self::ControllerMissedEvents => "controller-corrects-missed-events",
            Self::ControllerAmbiguousRpc => "controller-recovers-ambiguous-rpc",
            Self::SlowPeerHeld => "slow-peer-held-others-unaffected",
            Self::SlowPeerRecovery => "slow-peer-recovers",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    NotRun,
}

#[derive(Debug, Default, Clone)]
pub struct Tally {
    pub exercised: u64,
    pub failed: u64,
    /// The first few failure messages.
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    /// Failed the way it is expected to until the named issue is fixed.
    Xfail(String),
    /// Worked, so the hook should become a required check.
    Xpass(String),
    /// Not exercised, and why.
    Skipped(String),
    /// The state the behaviour is for was never reached, so nothing was shown
    /// either way: neither a pass nor a failure of the daemon.
    NotMet(String),
    /// Failed in some other way.
    Fail(String),
}

impl HookOutcome {
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Xfail(_) => "XFAIL",
            Self::Xpass(_) => "XPASS",
            Self::Skipped(_) => "SKIPPED",
            Self::NotMet(_) => "NOT MET",
            Self::Fail(_) => "FAIL",
        }
    }

    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Xfail(d)
            | Self::Xpass(d)
            | Self::Skipped(d)
            | Self::NotMet(d)
            | Self::Fail(d) => d,
        }
    }
}

/// Behaviour that depends on another issue.
#[derive(Debug, Clone)]
pub struct Hook {
    pub name: &'static str,
    pub issue: &'static str,
    pub outcome: HookOutcome,
}

#[derive(Debug, Default, Clone)]
pub struct CheckBook {
    tallies: BTreeMap<Check, Tally>,
    pub hooks: Vec<Hook>,
    /// Hooks that must work in this run.
    pub required: Requirements,
}

impl CheckBook {
    /// Counts one exercise of `check`.
    pub fn record(&mut self, check: Check, result: Result<(), String>) {
        let tally = self.tallies.entry(check).or_default();
        tally.exercised += 1;
        if let Err(why) = result {
            tally.failed += 1;
            if tally.details.len() < 10 {
                tally.details.push(why);
            }
        }
    }

    pub fn pass(&mut self, check: Check) {
        self.record(check, Ok(()));
    }

    pub fn fail(&mut self, check: Check, why: impl Into<String>) {
        self.record(check, Err(why.into()));
    }

    /// Records what a hook did.
    ///
    /// # Panics
    ///
    /// If `name` is not in [`hooks::HOOKS`].
    pub fn hook(&mut self, name: &'static str, outcome: HookOutcome) {
        let issue = hooks::find(name).expect("hook is in the table").issue;
        self.hooks.push(Hook {
            name,
            issue,
            outcome,
        });
    }

    /// How a hook counts in this run: a required one passes or fails, or says
    /// that its precondition was not met, which fails the run all the same.
    #[must_use]
    pub fn label(&self, hook: &Hook) -> &'static str {
        match (&hook.outcome, self.required.contains(hook.name)) {
            (HookOutcome::Xpass(_), true) => "PASS",
            (HookOutcome::NotMet(_), true) => "NOT MET",
            (_, true) => "FAIL",
            (outcome, false) => outcome.label(),
        }
    }

    /// The first failure recorded so far, for `--fail-fast`: a required check
    /// that failed, or a hook that would fail the run.
    #[must_use]
    pub fn first_failure(&self) -> Option<String> {
        let check = Check::ALL.iter().find_map(|&c| {
            let t = self.tallies.get(&c)?;
            (t.failed > 0).then(|| {
                format!(
                    "{}: {}",
                    c.name(),
                    t.details.first().map_or("", String::as_str)
                )
            })
        });
        check.or_else(|| {
            self.hooks
                .iter()
                .find(|h| {
                    self.label(h) == "FAIL"
                        || (self.required.contains(h.name)
                            && matches!(h.outcome, HookOutcome::NotMet(_)))
                })
                .map(|h| format!("{}: {:?}", h.name, h.outcome))
        })
    }

    #[must_use]
    pub fn tally(&self, check: Check) -> Tally {
        self.tallies.get(&check).cloned().unwrap_or_default()
    }

    #[must_use]
    pub fn status(&self, check: Check) -> Status {
        match self.tallies.get(&check) {
            None => Status::NotRun,
            Some(t) if t.failed > 0 => Status::Fail,
            Some(_) => Status::Pass,
        }
    }

    /// Every required check ran and none failed, no hook failed, and every
    /// required hook ran and worked. With `strict_xfail`, a hook not yet
    /// required that unexpectedly passes also fails the run.
    #[must_use]
    pub fn passed(&self, strict_xfail: bool) -> bool {
        let required_ran = self.required.iter().all(|name| {
            // Fixture-only hooks cannot run in a full run.
            hooks::find(name).is_some_and(|h| !h.full_run)
                || self.hooks.iter().any(|h| h.name == name)
        });
        required_ran
            && Check::ALL.iter().all(|&c| self.status(c) == Status::Pass)
            && self.hooks.iter().all(|h| {
                let required = self.required.contains(h.name);
                match h.outcome {
                    HookOutcome::Fail(_) => false,
                    HookOutcome::Xpass(_) => required || !strict_xfail,
                    HookOutcome::Xfail(_) | HookOutcome::Skipped(_) | HookOutcome::NotMet(_) => {
                        !required
                    }
                }
            })
    }

    // ── Judgements ───────────────────────────────────────────────────────────

    /// Records how one peer's table differed from what it should hold.
    pub fn judge_table(&mut self, peer: &str, step: &str, diff: &Diff) {
        let describe = || format!("{peer} after {step}: {}", diff.summary());
        for (check, bad) in [
            (Check::DownstreamMissing, !diff.missing.is_empty()),
            (Check::DownstreamStale, !diff.stale.is_empty()),
            (Check::DownstreamAttributes, !diff.wrong.is_empty()),
        ] {
            self.record(check, if bad { Err(describe()) } else { Ok(()) });
        }
    }

    /// Records the slowest of a step's changes against `bound`.
    pub fn judge_latency(&mut self, check: Check, step: &str, worst: Duration, bound: Duration) {
        self.record(
            check,
            if worst <= bound {
                Ok(())
            } else {
                Err(format!("{step}: {worst:?} exceeds {bound:?}"))
            },
        );
    }

    pub fn judge_silence(&mut self, peer: &str, silence: Duration, bound: Duration) {
        self.record(
            Check::KeepaliveSpacing,
            if silence <= bound {
                Ok(())
            } else {
                Err(format!("{peer}: silent for {silence:?}, bound {bound:?}"))
            },
        );
    }
}

/// Limits on what the daemon may grow to.
#[derive(Debug, Clone, Copy)]
pub struct ResourceBounds {
    /// Allowed growth between the early and late settled samples.
    pub max_rss_growth_mb: u64,
    pub max_fd_growth: u64,
    pub max_thread_growth: u64,
}

/// Settled samples needed before growth can be judged.
pub const MIN_SETTLED: usize = 4;

/// The upper median, or with `lower` the lower one.
fn median(mut v: Vec<u64>, lower: bool) -> Option<u64> {
    v.sort_unstable();
    let len = v.len();
    v.get(if lower {
        len.saturating_sub(1) / 2
    } else {
        len / 2
    })
    .copied()
}

/// Judges the peak RSS against the cap. Call it once nothing more will be
/// sampled; it only ever fails the check, which [`judge_resources`] passes.
pub fn judge_peak_rss(book: &mut CheckBook, peak_rss_kb: u64, max_rss_mb: u64) {
    let peak_mb = peak_rss_kb / 1024;
    if peak_mb > max_rss_mb {
        book.fail(
            Check::RssBounded,
            format!("peak RSS {peak_mb} MiB exceeds {max_rss_mb} MiB"),
        );
    }
}

/// Judges growth across `settled`, one sample per workload cycle taken with
/// the tables back at their nominal size.
///
/// The medians of the first and last thirds (at least two samples each) are
/// compared, leaning toward passing on ties between two, so that one odd
/// sample decides nothing. With fewer than [`MIN_SETTLED`] samples the growth
/// checks are left unrecorded, which fails the run as not run.
pub fn judge_resources(book: &mut CheckBook, settled: &[Sample], bounds: &ResourceBounds) {
    if settled.len() < MIN_SETTLED {
        return;
    }
    let third = (settled.len() / 3).max(2);
    let (early, late) = (&settled[..third], &settled[settled.len() - third..]);
    let mut judge = |check, what: &str, f: fn(&Sample) -> Option<u64>, allowed: u64| {
        let (Some(a), Some(b)) = (
            median(early.iter().filter_map(f).collect(), false),
            median(late.iter().filter_map(f).collect(), true),
        ) else {
            return;
        };
        book.record(
            check,
            if b <= a.saturating_add(allowed) {
                Ok(())
            } else {
                Err(format!("{what} grew from {a} to {b} (allowed +{allowed})"))
            },
        );
    };
    judge(
        Check::RssBounded,
        "settled RSS MiB",
        |s| Some(s.rss_kb / 1024),
        bounds.max_rss_growth_mb,
    );
    judge(
        Check::FdBounded,
        "open descriptors",
        |s| s.fds,
        bounds.max_fd_growth,
    );
    judge(
        Check::ThreadsBounded,
        "threads",
        |s| s.threads,
        bounds.max_thread_growth,
    );
}

/// Samples kept for percentiles. A day of churn produces tens of millions.
const RESERVOIR: usize = 100_000;

/// Latency samples in bounded memory: an exact count and maximum, and a
/// uniform reservoir (Algorithm R) for the percentiles.
#[derive(Debug)]
pub struct Samples {
    kept: Vec<Duration>,
    count: usize,
    max: Duration,
    rng: Rng,
}

impl Default for Samples {
    fn default() -> Self {
        Self {
            kept: Vec::new(),
            count: 0,
            max: Duration::ZERO,
            rng: Rng::new(0),
        }
    }
}

impl Samples {
    pub fn push(&mut self, sample: Duration) {
        self.count += 1;
        self.max = self.max.max(sample);
        if self.kept.len() < RESERVOIR {
            self.kept.push(sample);
        } else {
            let at = self.rng.below(self.count);
            if at < RESERVOIR {
                self.kept[at] = sample;
            }
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[must_use]
    pub fn summary(&self) -> Latencies {
        Latencies {
            count: self.count,
            max: self.max,
            ..latencies(&self.kept)
        }
    }
}

/// Percentiles of a latency sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Latencies {
    pub count: usize,
    pub p50: Duration,
    pub p99: Duration,
    pub max: Duration,
}

#[must_use]
pub fn latencies(samples: &[Duration]) -> Latencies {
    let mut v = samples.to_vec();
    v.sort_unstable();
    let at = |percent: usize| {
        v.get((v.len() * percent).div_ceil(100).saturating_sub(1))
            .copied()
            .unwrap_or_default()
    };
    Latencies {
        count: v.len(),
        p50: at(50),
        p99: at(99),
        max: at(100),
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::soak::wire::Prefix;

    fn prefix() -> Prefix {
        Prefix::new(Ipv4Addr::new(10, 0, 0, 0), 24)
    }

    /// A book in which everything ran and passed.
    fn all_passing() -> CheckBook {
        let mut book = CheckBook::default();
        for c in Check::ALL {
            book.pass(c);
        }
        book
    }

    #[test]
    fn a_check_that_never_ran_fails_the_run() {
        assert!(all_passing().passed(true));
        let mut book = CheckBook::default();
        assert!(!book.passed(false));
        for c in Check::ALL.into_iter().skip(1) {
            book.pass(c);
        }
        assert_eq!(book.status(Check::ALL[0]), Status::NotRun);
        assert!(!book.passed(false));
    }

    #[test]
    fn injected_missing_stale_and_wrong_routes_each_fail_their_check() {
        for (diff, check) in [
            (
                Diff {
                    missing: vec![prefix()],
                    ..Diff::default()
                },
                Check::DownstreamMissing,
            ),
            (
                Diff {
                    stale: vec![prefix()],
                    ..Diff::default()
                },
                Check::DownstreamStale,
            ),
            (
                Diff {
                    wrong: vec![(prefix(), "MED".to_string())],
                    ..Diff::default()
                },
                Check::DownstreamAttributes,
            ),
        ] {
            let mut book = all_passing();
            book.judge_table("observer", "step", &diff);
            assert_eq!(book.status(check), Status::Fail);
            let others = [
                Check::DownstreamMissing,
                Check::DownstreamStale,
                Check::DownstreamAttributes,
            ];
            for other in others.into_iter().filter(|&o| o != check) {
                assert_eq!(book.status(other), Status::Pass);
            }
            assert!(!book.passed(false));
        }
    }

    #[test]
    fn a_late_change_fails_and_one_at_the_bound_does_not() {
        let bound = Duration::from_secs(5);
        let mut book = all_passing();
        book.judge_latency(Check::WithdrawLatency, "step", bound, bound);
        assert!(book.passed(true));
        book.judge_latency(
            Check::WithdrawLatency,
            "step",
            bound + Duration::from_millis(1),
            bound,
        );
        assert_eq!(book.status(Check::WithdrawLatency), Status::Fail);
        assert!(!book.passed(false));
    }

    #[test]
    fn a_silent_healthy_peer_fails() {
        let mut book = all_passing();
        book.judge_silence("p", Duration::from_secs(7), Duration::from_secs(6));
        assert_eq!(book.status(Check::KeepaliveSpacing), Status::Fail);
    }

    #[test]
    fn hooks_never_pass_silently() {
        let mut book = all_passing();
        book.hook(hooks::REJECTED_OPEN, HookOutcome::Xfail("expected".into()));
        book.hook(hooks::READINESS, HookOutcome::Skipped("no API".into()));
        assert!(book.passed(true));
        book.hook(hooks::FSM_ERROR, HookOutcome::Xpass("recovered".into()));
        assert!(book.passed(false), "reported, not fatal by default");
        assert!(!book.passed(true));
        book.hook(hooks::LOCAL_PREF, HookOutcome::Fail("crashed".into()));
        assert!(!book.passed(false));
    }

    /// A promoted hook is a check like any other.
    /// `--fail-fast` stops on the first failed check, or a hook that fails
    /// the run, and on nothing else.
    #[test]
    fn the_first_failure_is_a_failed_check_or_a_failing_hook() {
        let mut book = CheckBook::default();
        book.pass(Check::DownstreamMissing);
        book.hook(hooks::LOCAL_PREF, HookOutcome::Xfail("expected".into()));
        assert_eq!(book.first_failure(), None);
        book.fail(Check::SlowPeerRecovery, "100 missing");
        let why = book.first_failure().unwrap();
        assert!(why.starts_with("slow-peer-recovers: 100 missing"), "{why}");

        let mut hooked = CheckBook {
            required: Requirements::new(&[]).unwrap(),
            ..CheckBook::default()
        };
        hooked.hook(hooks::SEND_HOLD, HookOutcome::Fail("never closed".into()));
        let why = hooked.first_failure().unwrap();
        assert!(why.starts_with(hooks::SEND_HOLD), "{why}");
    }

    #[test]
    fn a_required_hook_must_run_and_work() {
        let required = Requirements::new(&[hooks::BATCH_OVERFLOW.to_string()]).unwrap();
        let with = |outcome: Option<HookOutcome>| {
            let mut book = all_passing();
            book.required = required.clone();
            // The ones the table already requires do work here.
            for name in required.iter().filter(|&n| n != hooks::BATCH_OVERFLOW) {
                book.hook(name, HookOutcome::Xpass("works".into()));
            }
            if let Some(o) = outcome {
                book.hook(hooks::BATCH_OVERFLOW, o);
            }
            book
        };
        for failing in [
            None,
            Some(HookOutcome::Xfail("still broken".into())),
            Some(HookOutcome::NotMet("no queue was full".into())),
            Some(HookOutcome::Skipped("not run".into())),
        ] {
            assert!(!with(failing.clone()).passed(false), "{failing:?}");
        }
        let works = with(Some(HookOutcome::Xpass("delivered".into())));
        assert!(works.passed(true), "even under strict_xfail");
        assert_eq!(works.label(works.hooks.last().unwrap()), "PASS");
        // It fails the run, but does not say that the daemon failed (#609).
        let not_met = with(Some(HookOutcome::NotMet("no queue was full".into())));
        assert_eq!(not_met.label(not_met.hooks.last().unwrap()), "NOT MET");
        assert!(not_met.first_failure().is_some());
        let broken = with(Some(HookOutcome::Xfail("still".into())));
        assert_eq!(broken.label(broken.hooks.last().unwrap()), "FAIL");
    }

    const BOUNDS: ResourceBounds = ResourceBounds {
        max_rss_growth_mb: 20,
        max_fd_growth: 4,
        max_thread_growth: 4,
    };

    fn sample(rss_mb: u64, fds: u64) -> Sample {
        Sample {
            rss_kb: rss_mb * 1024,
            threads: Some(10),
            fds: Some(fds),
        }
    }

    fn judged(settled: &[Sample], peak_mb: u64) -> CheckBook {
        let mut book = CheckBook::default();
        judge_resources(&mut book, settled, &BOUNDS);
        judge_peak_rss(&mut book, peak_mb * 1024, 500);
        book
    }

    #[test]
    fn steady_resources_pass_and_a_leak_fails() {
        let steady: Vec<Sample> = [100, 104, 99, 102, 140, 101]
            .map(|mb| sample(mb, 30))
            .to_vec();
        let book = judged(&steady, 200);
        assert_eq!(book.status(Check::RssBounded), Status::Pass);
        assert_eq!(book.status(Check::FdBounded), Status::Pass);
        assert_eq!(book.status(Check::ThreadsBounded), Status::Pass);

        let leaking: Vec<Sample> = (0..9).map(|i| sample(100 + 10 * i, 30 + 3 * i)).collect();
        let book = judged(&leaking, 200);
        assert_eq!(book.status(Check::RssBounded), Status::Fail);
        assert_eq!(book.status(Check::FdBounded), Status::Fail);
        assert_eq!(book.status(Check::ThreadsBounded), Status::Pass);
    }

    #[test]
    fn a_peak_over_the_cap_fails_even_with_flat_settled_samples() {
        let book = judged(&[sample(100, 30); 6], 501);
        assert_eq!(book.status(Check::RssBounded), Status::Fail);
    }

    #[test]
    fn too_few_samples_leave_growth_not_run() {
        let book = judged(&[sample(100, 30); MIN_SETTLED - 1], 100);
        assert_eq!(book.status(Check::RssBounded), Status::NotRun);
        assert_eq!(book.status(Check::FdBounded), Status::NotRun);
    }

    #[test]
    fn samples_stay_bounded_with_an_exact_count_and_maximum() {
        let mut s = Samples::default();
        s.push(Duration::from_secs(9));
        for _ in 0..RESERVOIR * 3 {
            s.push(Duration::from_millis(1));
        }
        assert_eq!(s.kept.len(), RESERVOIR);
        let l = s.summary();
        assert_eq!(
            (l.count, l.max),
            (RESERVOIR * 3 + 1, Duration::from_secs(9))
        );
        assert_eq!(l.p99, Duration::from_millis(1));
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let ms: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        let l = latencies(&ms);
        assert_eq!(
            (l.count, l.p50, l.p99, l.max),
            (
                100,
                Duration::from_millis(50),
                Duration::from_millis(99),
                Duration::from_millis(100)
            )
        );
        assert_eq!(latencies(&[]), Latencies::default());
    }
}
