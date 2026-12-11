//! `soak` — seeded multi-peer churn and soak run against a real `ironbgpd`.
//! See "Churn and soak harness" in `tools/ironbgp-loadtest/README.md`.

#![forbid(unsafe_code)]

use std::{
    path::PathBuf,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use clap::{Parser, ValueEnum};
use ironbgp_loadtest::soak::{
    checks::Check,
    evidence::{self, Judged},
    fixture::Fixture,
    hooks::{self, Requirements},
    params::Params,
    runner::{self, Only, Options, Outcome},
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    /// A couple of minutes, for CI.
    Smoke,
    /// Larger tables, cycling for --duration-secs.
    Long,
}

// Each bool is an independent command-line switch.
#[allow(clippy::struct_excessive_bools)]
#[derive(Parser, Debug)]
#[command(
    name = "soak",
    about = "Churn and soak harness for ironbgpd (PRODUCTION_READINESS.md PR-6)"
)]
struct Args {
    #[arg(long, value_enum, default_value = "smoke")]
    mode: Mode,

    /// Seed of the workload; drawn from the clock when omitted
    #[arg(long)]
    seed: Option<u64>,

    /// Path to the ironbgpd binary
    #[arg(long, default_value = "target/release/ironbgpd")]
    daemon_bin: PathBuf,

    /// Evidence directory [default: `target/soak/MODE-SEED-UNIXTIME`]
    #[arg(long)]
    out: Option<PathBuf>,

    /// Keep cycling for at least this long (long mode default: 3600)
    #[arg(long)]
    duration_secs: Option<u64>,

    /// Run at least this many cycles (fewer than 5 cannot judge resource
    /// growth, so the run fails)
    #[arg(long)]
    cycles: Option<u32>,

    /// Originated routes the controller maintains
    #[arg(long)]
    controller_routes: Option<usize>,

    /// Routes each healthy source announces
    #[arg(long)]
    source_routes: Option<usize>,

    /// How long a step may take to reach every observer
    #[arg(long)]
    converge_deadline_secs: Option<u64>,

    /// A change slower than this fails, even if it arrives
    #[arg(long)]
    late_bound_ms: Option<u64>,

    /// Longest silence a healthy peer may see (hold time is 9 s)
    #[arg(long)]
    silence_bound_ms: Option<u64>,

    /// Cap on the daemon's resident memory
    #[arg(long)]
    max_rss_mb: Option<u64>,

    /// Also fail when a behaviour expected to fail unexpectedly works
    #[arg(long)]
    strict_xfail: bool,

    /// Stop at the first failed check or hook, keeping the evidence. For
    /// negative controls against a deliberately broken daemon
    #[arg(long)]
    fail_fast: bool,

    /// Require a hook to work, by name or issue (`164`); repeatable
    #[arg(long, value_name = "NAME|ISSUE")]
    require: Vec<String>,

    /// Run only the failing workload recorded in this fixture file, with
    /// exactly its parameters and daemon configuration
    #[arg(
        long,
        value_name = "FIXTURE",
        conflicts_with_all = [
            "mode", "seed", "duration_secs", "cycles", "controller_routes", "source_routes",
            "converge_deadline_secs", "late_bound_ms", "silence_bound_ms", "max_rss_mb",
            "strict_xfail",
        ]
    )]
    reproduce: Option<PathBuf>,

    /// Print the hooks that can be required, then exit
    #[arg(long)]
    list_hooks: bool,

    /// Commit under test, when it cannot be read with git
    #[arg(long)]
    commit: Option<String>,

    /// Recorded with the evidence, e.g. what else the machine was running
    #[arg(long, default_value = "")]
    note: String,

    /// Run even though the daemon could write the kernel routing table
    #[arg(long)]
    allow_kernel_routes: bool,

    /// `RUST_LOG` for the daemon. FIB write errors are off by default: an
    /// unprivileged daemon logs one per route.
    #[arg(long, default_value = "warn,ironbgpd::fib=error")]
    daemon_log: String,
}

/// The full workload's parameters from the command line.
fn full_run_params(args: &Args) -> Params {
    let seed = args.seed.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs())
    });
    let mut params = match args.mode {
        Mode::Smoke => Params::smoke(seed),
        Mode::Long => Params::long(seed),
    };
    let set = |target: &mut u64, v: Option<u64>| {
        if let Some(v) = v {
            *target = v;
        }
    };
    set(&mut params.duration_secs, args.duration_secs);
    set(
        &mut params.converge_deadline_secs,
        args.converge_deadline_secs,
    );
    set(&mut params.late_bound_ms, args.late_bound_ms);
    set(&mut params.silence_bound_ms, args.silence_bound_ms);
    set(&mut params.max_rss_mb, args.max_rss_mb);
    params.cycles = args.cycles.unwrap_or(params.cycles);
    params.controller_routes = args.controller_routes.unwrap_or(params.controller_routes);
    params.source_routes = args.source_routes.unwrap_or(params.source_routes);
    params
}

/// The verdict and exit status.
fn judge(outcome: &Outcome, only: Option<&Only>, strict_xfail: bool) -> (&'static str, u8) {
    let Some(only) = only else {
        let verdict = evidence::verdict(outcome, strict_xfail);
        return (verdict, u8::from(verdict != "PASS"));
    };
    let result = outcome.book.hooks.iter().find(|h| h.name == only.hook);
    let daemon_died = outcome.book.tally(Check::DaemonAlive).failed > 0;
    hooks::judge_reproduction(
        result.map(|h| &h.outcome),
        outcome.book.required.contains(only.hook),
        outcome.aborted.is_some() || daemon_died,
    )
}

/// Reads the arguments into what to run.
fn plan(args: &Args) -> Result<(Params, Option<Only>), String> {
    let Some(path) = &args.reproduce else {
        return Ok((full_run_params(args), None));
    };
    let fixture = Fixture::load(path)?;
    let hook = hooks::find(&fixture.hook).ok_or("unknown hook")?.name;
    Ok((
        fixture.workload,
        Some(Only {
            hook,
            daemon_config: fixture.daemon_config,
        }),
    ))
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    if args.list_hooks {
        for h in hooks::HOOKS {
            println!(
                "{:45} {:8} {}{}",
                h.name,
                h.issue,
                if h.required {
                    "required"
                } else {
                    "not required"
                },
                if h.full_run {
                    ""
                } else {
                    " (--reproduce only)"
                }
            );
        }
        return ExitCode::SUCCESS;
    }
    let cannot = |e: String| {
        eprintln!("soak: cannot run: {e}");
        ExitCode::from(2)
    };
    let (required, params, only) =
        match Requirements::new(&args.require).and_then(|r| plan(&args).map(|(p, o)| (r, p, o))) {
            Ok(planned) => planned,
            Err(e) => return cannot(e),
        };

    let started = SystemTime::now();
    let stamp = started
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = only.as_ref().map_or(params.mode.as_str(), |o| o.hook);
    let dir = args
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("target/soak/{name}-{}-{stamp}", params.seed)));
    let mut env = evidence::environment(&args.daemon_bin, args.commit.as_deref(), &args.note);

    let options = Options {
        daemon_bin: args.daemon_bin.clone(),
        dir: dir.clone(),
        rust_log: args.daemon_log.clone(),
        allow_kernel_routes: args.allow_kernel_routes,
        required,
        only: only.clone(),
        fail_fast: args.fail_fast,
    };
    let outcome = match runner::run(params.clone(), options).await {
        Ok(o) => o,
        Err(e) => return cannot(e),
    };
    env.load_average_end = evidence::load_average();
    let (verdict, status) = judge(&outcome, only.as_ref(), args.strict_xfail);
    let judged = Judged {
        verdict,
        strict_xfail: args.strict_xfail,
        reproducing: only.as_ref().map(|o| o.hook),
    };
    match evidence::write(&dir, &outcome, &params, &env, started, judged) {
        Ok(markdown) => println!("\n{markdown}"),
        Err(e) => return cannot(format!("writing evidence into {}: {e}", dir.display())),
    }
    println!("evidence: {}", dir.display());
    ExitCode::from(status)
}
