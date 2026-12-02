//! What a run leaves behind: `summary.json`, `summary.md`, `resources.csv`,
//! beside `events.log`, the daemon's logs and its config.

use std::{
    fmt::Write as _,
    path::Path,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

use super::{
    checks::{Check, Latencies, Status, latencies},
    params::Params,
    runner::Outcome,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct Environment {
    pub commit: String,
    /// Uncommitted changes were present, so the commit does not describe what
    /// ran. Null when `git` could not say.
    pub dirty: Option<bool>,
    pub rustc: String,
    pub os: String,
    pub cpu: String,
    pub cores: usize,
    pub memory_gib: u64,
    pub daemon_binary: String,
    pub load_average_start: String,
    pub load_average_end: String,
    /// A note the operator attached, such as what else the machine was doing.
    pub operator_note: String,
}

fn run_text(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[must_use]
pub fn load_average() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .or_else(|| run_text("sysctl", &["-n", "vm.loadavg"]))
        .map_or_else(|| "unknown".to_string(), |s| s.trim().to_string())
}

fn cpu_model() -> Option<String> {
    let from_proc = std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|s| {
        s.lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
    });
    from_proc.or_else(|| run_text("sysctl", &["-n", "machdep.cpu.brand_string"]))
}

fn memory_gib() -> u64 {
    let kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .or_else(|| {
            run_text("sysctl", &["-n", "hw.memsize"])
                .and_then(|v| v.parse::<u64>().ok())
                .map(|b| b / 1024)
        })
        .unwrap_or(0);
    (kib + 512 * 1024) / (1024 * 1024)
}

/// Gathers the environment. `commit` overrides what `git` reports, for runs
/// from a tree without its repository.
#[must_use]
pub fn environment(daemon_bin: &Path, commit: Option<&str>, note: &str) -> Environment {
    let git_commit = run_text("git", &["rev-parse", "HEAD"]);
    let dirty = run_text("git", &["status", "--porcelain"]).map(|s| !s.is_empty());
    Environment {
        commit: commit
            .map(ToString::to_string)
            .or(git_commit)
            .unwrap_or_else(|| "unknown".to_string()),
        dirty,
        rustc: run_text("rustc", &["--version"]).unwrap_or_else(|| "unknown".to_string()),
        os: run_text("uname", &["-srm"]).unwrap_or_else(|| std::env::consts::OS.to_string()),
        cpu: cpu_model().unwrap_or_else(|| std::env::consts::ARCH.to_string()),
        cores: std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        memory_gib: memory_gib(),
        daemon_binary: daemon_bin.display().to_string(),
        load_average_start: load_average(),
        load_average_end: String::new(),
        operator_note: note.to_string(),
    }
}

/// How a finished run was judged.
#[derive(Debug, Clone, Copy)]
pub struct Judged<'a> {
    pub verdict: &'static str,
    pub strict_xfail: bool,
    pub reproducing: Option<&'a str>,
}

#[derive(Serialize)]
struct CheckRecord {
    name: &'static str,
    status: &'static str,
    exercised: u64,
    failed: u64,
    details: Vec<String>,
}

#[derive(Serialize)]
struct HookRecord {
    name: &'static str,
    issue: &'static str,
    /// Whether this run required it to work.
    required: bool,
    outcome: &'static str,
    detail: String,
}

#[derive(Serialize)]
struct LatencyRecord {
    count: usize,
    p50_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

fn latency_record(l: Latencies) -> LatencyRecord {
    let ms = |d: Duration| (d.as_secs_f64() * 100_000.0).round() / 100.0;
    LatencyRecord {
        count: l.count,
        p50_ms: ms(l.p50),
        p99_ms: ms(l.p99),
        max_ms: ms(l.max),
    }
}

#[derive(Serialize)]
struct Summary<'a> {
    verdict: &'static str,
    strict_xfail: bool,
    /// The hook this run set out to reproduce, if it was not a full run.
    reproducing: Option<&'a str>,
    started_unix: u64,
    elapsed_secs: f64,
    aborted: Option<&'a str>,
    environment: &'a Environment,
    parameters: &'a Params,
    cycles: u32,
    steps: u64,
    checks: Vec<CheckRecord>,
    hooks: Vec<HookRecord>,
    announce_latency: LatencyRecord,
    withdraw_latency: LatencyRecord,
    readvertise_latency: LatencyRecord,
    /// How many of those had their deadline moved by a released old value.
    deadlines_from_release: u64,
    reconnect: LatencyRecord,
    peak_rss_mib: u64,
    peak_threads: Option<u64>,
    peak_open_descriptors: Option<u64>,
    settled_rss_mib: Vec<u64>,
    daemon_warnings: usize,
    daemon_errors: usize,
    daemon_log_samples: Vec<String>,
    notes: &'a [String],
}

/// `PASS` or `FAIL`.
#[must_use]
pub fn verdict(outcome: &Outcome, strict_xfail: bool) -> &'static str {
    if outcome.aborted.is_none() && outcome.book.passed(strict_xfail) {
        "PASS"
    } else {
        "FAIL"
    }
}

fn summary<'a>(
    outcome: &'a Outcome,
    params: &'a Params,
    env: &'a Environment,
    started: SystemTime,
    judged: Judged<'a>,
) -> Summary<'a> {
    let checks = Check::ALL
        .iter()
        // A reproduction is not meant to exercise the required checks.
        .filter(|&&c| judged.reproducing.is_none() || outcome.book.status(c) != Status::NotRun)
        .map(|&c| {
            let t = outcome.book.tally(c);
            CheckRecord {
                name: c.name(),
                status: match outcome.book.status(c) {
                    Status::Pass => "PASS",
                    Status::Fail => "FAIL",
                    Status::NotRun => "NOT RUN",
                },
                exercised: t.exercised,
                failed: t.failed,
                details: t.details,
            }
        })
        .collect();
    let hooks = outcome
        .book
        .hooks
        .iter()
        .map(|h| HookRecord {
            name: h.name,
            issue: h.issue,
            required: outcome.book.required.contains(h.name),
            outcome: outcome.book.label(h),
            detail: h.outcome.detail().to_string(),
        })
        .collect();
    let mut samples = Vec::new();
    let reconnects: Vec<Duration> = outcome.timings.reconnect.iter().map(|r| r.1).collect();
    for (_, log) in &outcome.daemon_logs {
        for s in &log.samples {
            if samples.len() < 10 && !samples.contains(s) {
                samples.push(s.clone());
            }
        }
    }
    Summary {
        verdict: judged.verdict,
        strict_xfail: judged.strict_xfail,
        reproducing: judged.reproducing,
        started_unix: started
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        elapsed_secs: started.elapsed().map_or(0.0, |d| d.as_secs_f64()),
        aborted: outcome.aborted.as_deref(),
        environment: env,
        parameters: params,
        cycles: outcome.cycles,
        steps: outcome.steps,
        checks,
        hooks,
        announce_latency: latency_record(outcome.timings.announce.summary()),
        withdraw_latency: latency_record(outcome.timings.withdraw.summary()),
        readvertise_latency: latency_record(outcome.timings.readvertise.summary()),
        deadlines_from_release: outcome.timings.from_release,
        reconnect: latency_record(latencies(&reconnects)),
        peak_rss_mib: outcome.peak.map_or(0, |p| p.rss_kb / 1024),
        peak_threads: outcome.peak.and_then(|p| p.threads),
        peak_open_descriptors: outcome.peak.and_then(|p| p.fds),
        settled_rss_mib: outcome.settled.iter().map(|s| s.rss_kb / 1024).collect(),
        daemon_warnings: outcome.daemon_logs.iter().map(|l| l.1.warnings).sum(),
        daemon_errors: outcome.daemon_logs.iter().map(|l| l.1.errors).sum(),
        daemon_log_samples: samples,
        notes: &outcome.notes,
    }
}

fn markdown(s: &Summary<'_>) -> String {
    let mut m = String::new();
    let e = s.environment;
    let _ = writeln!(
        m,
        "# Soak run: {}\n\n- mode `{}`, seed `{}`, commit `{}`{}\n- {} / {} / {} cores / {} GiB\n\
         - load average at start `{}`, at end `{}`\n- {:.0} s, {} cycles, {} steps",
        s.verdict,
        s.parameters.mode,
        s.parameters.seed,
        e.commit,
        match e.dirty {
            Some(true) => " (dirty tree)",
            Some(false) => "",
            None => " (tree state not checked)",
        },
        e.cpu,
        e.os,
        e.cores,
        e.memory_gib,
        e.load_average_start,
        e.load_average_end,
        s.elapsed_secs,
        s.cycles,
        s.steps,
    );
    if !e.operator_note.is_empty() {
        let _ = writeln!(m, "- note: {}", e.operator_note);
    }
    if let Some(hook) = s.reproducing {
        let _ = writeln!(
            m,
            "- reproducing only `{hook}`; the checks listed are the incidental ones"
        );
    }
    if let Some(why) = s.aborted {
        let _ = writeln!(m, "\n**Aborted:** {why}");
    }
    m.push_str(
        "\n## Required checks\n\n| check | status | exercised | failed |\n|---|---|---|---|\n",
    );
    for c in &s.checks {
        let _ = writeln!(
            m,
            "| {} | {} | {} | {} |",
            c.name, c.status, c.exercised, c.failed
        );
    }
    for c in s.checks.iter().filter(|c| !c.details.is_empty()) {
        let _ = writeln!(m, "\n### {}\n", c.name);
        for d in c.details.iter().take(3) {
            let _ = writeln!(m, "- {d}");
        }
    }
    m.push_str(
        "\n## Waiting on other work\n\n| hook | issue | outcome | detail |\n|---|---|---|---|\n",
    );
    for h in &s.hooks {
        let _ = writeln!(
            m,
            "| {}{} | {} | {} | {} |",
            h.name,
            if h.required { " (required)" } else { "" },
            h.issue,
            h.outcome,
            h.detail
        );
    }
    m.push_str("\n## Measurements\n\n| latency | samples | p50 ms | p99 ms | max ms |\n|---|---|---|---|---|\n");
    for (name, l) in [
        ("announce or change", &s.announce_latency),
        ("withdraw", &s.withdraw_latency),
        ("re-advertisement under MRAI", &s.readvertise_latency),
        ("reconnect", &s.reconnect),
    ] {
        let _ = writeln!(
            m,
            "| {name} | {} | {} | {} | {} |",
            l.count, l.p50_ms, l.p99_ms, l.max_ms
        );
    }
    let show = |v: Option<u64>| v.map_or_else(|| "unknown".to_string(), |v| v.to_string());
    let _ = writeln!(
        m,
        "\n- re-advertisement deadlines counted from a released old value: {}\n\
         - peak RSS {} MiB; peak threads {}; peak open descriptors {}\n- settled RSS by cycle \
         (MiB): {:?}\n- daemon log: {} warnings, {} errors",
        s.deadlines_from_release,
        s.peak_rss_mib,
        show(s.peak_threads),
        show(s.peak_open_descriptors),
        s.settled_rss_mib,
        s.daemon_warnings,
        s.daemon_errors,
    );
    for n in s.notes {
        let _ = writeln!(m, "- {n}");
    }
    m
}

/// Writes the evidence files into `dir` and returns the Markdown summary.
///
/// # Errors
///
/// If a file cannot be written.
pub fn write(
    dir: &Path,
    outcome: &Outcome,
    params: &Params,
    env: &Environment,
    started: SystemTime,
    judged: Judged<'_>,
) -> std::io::Result<String> {
    let s = summary(outcome, params, env, started, judged);
    let json = serde_json::to_string_pretty(&s).map_err(std::io::Error::other)?;
    std::fs::write(dir.join("summary.json"), json)?;
    let md = markdown(&s);
    std::fs::write(dir.join("summary.md"), &md)?;
    let mut csv = String::from("seconds,rss_kib,threads,open_descriptors\n");
    for (at, sample) in &outcome.series {
        let n = |v: Option<u64>| v.map_or_else(String::new, |v| v.to_string());
        let _ = writeln!(
            csv,
            "{at:.1},{},{},{}",
            sample.rss_kb,
            n(sample.threads),
            n(sample.fds)
        );
    }
    std::fs::write(dir.join("resources.csv"), csv)?;
    Ok(md)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soak::{checks::HookOutcome, hooks};

    fn passing() -> Outcome {
        let mut o = Outcome::default();
        for c in Check::ALL {
            o.book.pass(c);
        }
        o
    }

    #[test]
    fn an_aborted_run_fails_whatever_its_checks_say() {
        let mut o = passing();
        assert_eq!(verdict(&o, true), "PASS");
        o.aborted = Some("daemon exited".to_string());
        assert_eq!(verdict(&o, false), "FAIL");
    }

    #[test]
    fn the_evidence_files_name_failures_and_hooks() {
        let dir = std::env::temp_dir().join(format!("soak-evidence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut o = passing();
        o.book
            .fail(Check::DownstreamStale, "observer after step: 1 stale");
        o.book
            .hook(hooks::READINESS, HookOutcome::Skipped("no API".to_string()));
        let env = environment(Path::new("pathvectord"), Some("abc123"), "shared host");
        let judged = Judged {
            verdict: verdict(&o, false),
            strict_xfail: false,
            reproducing: None,
        };
        let md = write(&dir, &o, &Params::smoke(7), &env, SystemTime::now(), judged).unwrap();
        assert!(md.starts_with("# Soak run: FAIL"), "{md}");
        assert!(md.contains("1 stale") && md.contains("SKIPPED") && md.contains("shared host"));
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(json["verdict"], "FAIL");
        assert_eq!(json["parameters"]["seed"], 7);
        assert_eq!(json["environment"]["commit"], "abc123");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
