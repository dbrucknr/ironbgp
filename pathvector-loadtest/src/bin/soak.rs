//! `soak` — seeded multi-peer churn and soak run against a real `pathvectord`.
//! See "Churn and soak harness" in `pathvector-loadtest/README.md`.

use std::{
    path::PathBuf,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use clap::{Parser, ValueEnum};
use pathvector_loadtest::soak::{evidence, params::Params, runner};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    /// A couple of minutes, for CI.
    Smoke,
    /// Larger tables, cycling for --duration-secs.
    Long,
}

#[derive(Parser, Debug)]
#[command(
    name = "soak",
    about = "Churn and soak harness for pathvectord (PRODUCTION_READINESS.md PR-6)"
)]
struct Args {
    #[arg(long, value_enum, default_value = "smoke")]
    mode: Mode,

    /// Seed of the workload; drawn from the clock when omitted
    #[arg(long)]
    seed: Option<u64>,

    /// Path to the pathvectord binary
    #[arg(long, default_value = "target/release/pathvectord")]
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
    #[arg(long, default_value = "warn,pathvectord::fib=error")]
    daemon_log: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let seed = args.seed.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs())
    });
    let (mut params, mode) = match args.mode {
        Mode::Smoke => (Params::smoke(seed), "smoke"),
        Mode::Long => (Params::long(seed), "long"),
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

    let started = SystemTime::now();
    let stamp = started
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let dir = args
        .out
        .unwrap_or_else(|| PathBuf::from(format!("target/soak/{mode}-{seed}-{stamp}")));
    let mut env = evidence::environment(&args.daemon_bin, args.commit.as_deref(), &args.note);

    let outcome = match runner::run(
        params.clone(),
        &args.daemon_bin,
        &dir,
        &args.daemon_log,
        args.allow_kernel_routes,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("soak: cannot run: {e}");
            return ExitCode::from(2);
        }
    };
    env.load_average_end = evidence::load_average();
    match evidence::write(&dir, &outcome, &params, &env, started, args.strict_xfail) {
        Ok(markdown) => println!("\n{markdown}"),
        Err(e) => {
            eprintln!("soak: cannot write evidence into {}: {e}", dir.display());
            return ExitCode::from(2);
        }
    }
    println!("evidence: {}", dir.display());
    if evidence::verdict(&outcome, args.strict_xfail) == "PASS" {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
