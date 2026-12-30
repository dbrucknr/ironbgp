//! `headtohead` — the same full-table workload against `ironbgpd`, BIRD,
//! FRR, `GoBGP`, `OpenBGPD`, `RustyBGP` and Holo.
//!
//! `--mode outbound` measures the other direction instead: how long each
//! daemon (`ironbgpd`, BIRD, FRR, `GoBGP`, `OpenBGPD`, `ExaBGP`, `RustyBGP`)
//! takes to send N originated routes to one BIRD receiver (`outbound.rs`).
//!
//! `--mode reference` compares outcomes instead of speed: scripted BGP events
//! into `ironbgpd`, BIRD, FRR and `GoBGP`, and what each sends on, against what
//! the RFCs fix (`reference/`).
//!
//! In the inbound mode every daemon gets the same input: `--peers` simulated eBGP peers, each
//! replaying a different collector peer's table from an MRT dump (the
//! fullest ones; peer `i` sends every route whose RIB entry carries the `i`-th
//! fullest Peer Index, RFC 6396 §4.3.4), all at once, followed
//! by End-of-RIB and a sentinel route (`198.18.<i>.1/32`, RFC 2544
//! benchmarking space). The clock starts when the peers start writing
//! (UPDATEs built beforehand) and stops when a poll of the daemon's own
//! table shows every sentinel: each daemon applies one peer's UPDATEs in
//! order, so by then it has taken in every route before it.
//!
//! Each peer prepends its own AS to the `AS_PATH` the collector recorded
//! (`aspath.rs`), as a real eBGP neighbour does, so a daemon's first-AS
//! check (RFC 4271 §6.3, a MAY) passes at its default.
//!
//! Configuration is matched as closely as each daemon allows (`configs.rs`):
//! listen on the host's address, port 1179 (Holo: 179, which it cannot
//! change), host networking, passive sessions, import everything,
//! export nothing, no kernel route installation, next hops resolvable
//! through the host's default route. Memory and CPU are read from the BGP
//! processes this run started (`/proc/<pid>`): the spawned `ironbgpd`, or the
//! `bird`, `bgpd` (FRR's zebra is reported too; every one of `OpenBGPD`'s
//! `bgpd` processes, summed), `gobgpd`, `rustybgpd` or `holod` descended from
//! the run's container, never a same-named process found elsewhere on the
//! host.
//!
//! Before every run the harness waits `--cooldown-secs`, then until the CPU
//! package temperature (`x86_pkg_temp`) is back within 5 °C of the idle
//! temperature it read at startup, up to `--cooldown-max-secs`, so a daemon
//! that runs after a multi-core one does not start on a hot, slower-boosting
//! CPU.
//!
//! A run that fails (a daemon that does not start, a send error, a daemon
//! process that exits during the run, no convergence by `--timeout-secs`, a
//! container that cannot be removed afterwards) is listed in the report with
//! its cause, and the command then exits 1. A daemon that cannot take the
//! workload is reported, never left out.
//!
//! Requires Docker and the images named by the `--*-image` options; ironbgpd
//! runs from `--ironbgpd-bin`. Linux only (host networking, `/proc`).

#![forbid(unsafe_code)]

mod aspath;
mod configs;
mod outbound;
mod parse;
mod reference;
// `capacity`'s route generator, shared rather than copied.
#[allow(dead_code)]
#[path = "../../../../ironbgp-stress/src/shared/workload.rs"]
mod workload;

/// `GoBGP`'s gRPC API (build.rs), which `RustyBGP` also serves.
#[allow(
    clippy::all,
    clippy::pedantic,
    dead_code,
    unused_imports,
    non_camel_case_types
)]
mod gobgp_api {
    include!(concat!(env!("OUT_DIR"), "/api.rs"));
}

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use clap::Parser;
use configs::{Kind, Setup, loader_addr, loader_as, sentinel};
use ironbgp_client::{DaemonClient, IronbgpClient};
use ironbgp_loadtest::peer::PeerHandle;
use ironbgp_mrt::{
    mrt::{RibEntry, Window},
    read_mrt_peer_views,
    speaker::{build_update_messages, end_of_rib_ipv4},
};
use tokio::{
    process::Command,
    time::{sleep, timeout_at},
};

#[derive(Parser, Debug)]
#[command(
    name = "headtohead",
    about = "Full-table workload against ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, RustyBGP and Holo; \
             --mode outbound: sending N routes to a BIRD receiver; \
             --mode reference: scripted events, outcomes compared with the RFCs"
)]
struct Args {
    /// inbound: take in full tables from `--peers` peers. outbound: send
    /// `--routes` originated routes to one BIRD receiver. reference: compare
    /// what each daemon sends on after scripted events with what the RFCs fix.
    #[arg(long, value_enum, default_value_t = Mode::Inbound)]
    mode: Mode,

    /// MRT `TABLE_DUMP_V2` file (.mrt or .gz); inbound only
    #[arg(long, required_if_eq("mode", "inbound"))]
    mrt: Option<PathBuf>,

    /// Outbound only: comma-separated table sizes to send, e.g. 100000,1000000
    #[arg(long, default_value = "1000000", value_delimiter = ',')]
    routes: Vec<u32>,

    /// Outbound only: routes per `OriginateRoutes` call or `AddPathStream`
    /// message (as `capacity`)
    #[arg(long, default_value_t = 10_000)]
    batch: usize,

    /// Comma-separated peer counts to run, e.g. 1,4,8
    #[arg(long, default_value = "1,4,8", value_delimiter = ',')]
    peers: Vec<u8>,

    /// Runs per daemon and peer count
    #[arg(long, default_value_t = 3)]
    runs: u32,

    /// Keep only the first N routes of each peer's table: a quick check
    /// that every daemon runs, not a measurement. Full tables when omitted.
    #[arg(long)]
    routes_per_peer: Option<usize>,

    /// Comma-separated daemons. Inbound (default): ironbgpd,bird,frr,gobgp,
    /// openbgpd,rustybgp,holo. Outbound (default): ironbgpd,bird,frr,gobgp,
    /// openbgpd,exabgp,rustybgp. Reference (default): ironbgpd,bird,frr,gobgp
    #[arg(long, value_delimiter = ',')]
    daemons: Option<Vec<String>>,

    #[arg(long, default_value = "target/release/ironbgpd")]
    ironbgpd_bin: PathBuf,
    /// Reference only: the image ironbgpd's binary is mounted into. Its glibc
    /// must be at least as new as the build host's.
    #[arg(long, default_value = "ubuntu:24.04")]
    ironbgpd_image: String,
    /// Reference only: run only the scenarios whose name contains this
    #[arg(long)]
    scenario: Option<String>,
    #[arg(long, default_value = "h2h-bird:3.4.1")]
    bird_image: String,
    #[arg(long, default_value = "quay.io/frrouting/frr:10.7.1")]
    frr_image: String,
    #[arg(long, default_value = "h2h-gobgp:4.12.0")]
    gobgp_image: String,
    #[arg(long, default_value = "h2h-openbgpd:9.3")]
    openbgpd_image: String,
    #[arg(long, default_value = "h2h-rustybgp:0.2.0")]
    rustybgp_image: String,
    #[arg(long, default_value = "h2h-holo:0.9.0")]
    holo_image: String,
    #[arg(long, default_value = "h2h-exabgp:5.0.15")]
    exabgp_image: String,

    /// FRR only: set `bgp input-queue-limit` (default 10000 messages). With
    /// the default, FRR stops reading a peer while its input queue is full
    /// and, in these runs, took ~28 s to resume once it had drained.
    #[arg(long)]
    frr_input_queue_limit: Option<u32>,

    /// Seconds to wait for one run to converge
    #[arg(long, default_value_t = 900)]
    timeout_secs: u64,

    /// Address the daemons listen on and the peers connect to (default: the
    /// host's primary IPv4 address). Not 127.0.0.1: FRR's zebra does not
    /// track loopback addresses, and bgpd refuses a session whose local
    /// address it cannot place ("No path to specified Neighbor"). Peers still
    /// connect from 127.0.0.2.., and the traffic stays on the host.
    #[arg(long)]
    daemon_addr: Option<Ipv4Addr>,

    /// Configs, logs and results
    #[arg(long, default_value = "target/headtohead")]
    work_dir: PathBuf,

    /// Seconds to wait before every run, at least
    #[arg(long, default_value_t = 30)]
    cooldown_secs: u64,

    /// Seconds to wait before a run at most, for the CPU package to return to
    /// within 5 °C of its idle temperature
    #[arg(long, default_value_t = 300)]
    cooldown_max_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Mode {
    Inbound,
    Outbound,
    Reference,
}

type Res<T> = Result<T, String>;

const POLL: Duration = Duration::from_millis(100);
/// The longest one control query (gRPC, `docker exec`) may take.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// How far above its idle temperature the CPU package may be when a run
/// starts.
const COOLDOWN_MARGIN_C: f64 = 5.0;

/// One measured run.
#[derive(Debug, Clone)]
struct Outcome {
    daemon: String,
    peers: usize,
    prefixes_sent: u64,
    converge: Duration,
    best_routes: u64,
    stable: bool,
    peak_rss_kib: u64,
    cpu_secs: f64,
    extra: String,
    /// CPU package temperature when the run started, if readable.
    start_temp_c: Option<f64>,
}

/// One run that produced no measurement.
#[derive(Debug, Clone)]
struct Failure {
    daemon: String,
    peers: usize,
    run: u32,
    error: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

/// `Ok(false)` if any run failed.
/// The numeric options a run cannot use, refused before anything starts: a
/// bad value found later would stop the harness with a daemon running.
fn validate(args: &Args) -> Res<()> {
    let bad = |what: &str| Err(format!("--{what}"));
    if args.batch == 0 {
        return bad("batch must be at least 1");
    }
    if args.runs == 0 {
        return bad("runs must be at least 1");
    }
    if args.timeout_secs == 0 {
        return bad("timeout-secs must be at least 1");
    }
    if args.routes_per_peer == Some(0) {
        return bad("routes-per-peer must be at least 1");
    }
    if args.frr_input_queue_limit == Some(0) {
        return bad("frr-input-queue-limit must be at least 1");
    }
    if args.peers.is_empty() || args.peers.iter().any(|&p| p == 0 || p > MAX_PEERS) {
        return Err(format!("--peers must each be 1 to {MAX_PEERS}"));
    }
    if args.routes.is_empty()
        || args
            .routes
            .iter()
            .any(|&n| n == 0 || n > workload::MAX_BASE)
    {
        return Err(format!("--routes must each be 1 to {}", workload::MAX_BASE));
    }
    Ok(())
}

/// The most simulated peers: their addresses are 127.0.0.2 up, one octet.
const MAX_PEERS: u8 = 250;

async fn run(mut args: Args) -> Res<bool> {
    validate(&args)?;
    if args.mode == Mode::Reference {
        let kinds = kinds(args.mode, args.daemons.as_deref())?;
        return reference::run(&args, &kinds).await;
    }
    // Read first, before parsing the dump heats anything up.
    let idle_c = package_temp_c();
    let power = cpu_power_settings();
    println!("CPU power: {power}");
    match idle_c {
        Some(t) => println!("CPU package idle at {t:.0} °C"),
        None => println!("CPU package temperature unreadable: cool-down is time only"),
    }
    if args.daemon_addr.is_none() {
        args.daemon_addr = Some(host_address().await?);
    }
    println!(
        "daemons listen on {}:{} (Holo: {})",
        args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST),
        configs::PORT,
        configs::HOLO_PORT
    );
    let kinds = kinds(args.mode, args.daemons.as_deref())?;
    if args.mode == Mode::Outbound {
        return outbound::run(&args, &kinds, idle_c, power).await;
    }
    let mrt = args
        .mrt
        .clone()
        .ok_or("--mrt is required in inbound mode")?;
    let max_peers = usize::from(*args.peers.iter().max().ok_or("no --peers")?);
    let (views, msgs) = load_workload(&mrt, max_peers, args.routes_per_peer)?;

    std::fs::create_dir_all(&args.work_dir).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for &peers in &args.peers {
        let peers = usize::from(peers);
        for &kind in &kinds {
            for r in 0..args.runs {
                let start_temp_c = cool_down(&args, idle_c).await;
                print!(
                    "▶ {kind:?} × {peers} peers, run {}{} … ",
                    r + 1,
                    start_temp_c
                        .map(|t| format!(" (CPU {t:.0} °C)"))
                        .unwrap_or_default()
                );
                let o = one_run(&args, kind, peers, r + 1, &msgs, &views)
                    .await
                    .map(|o| Outcome { start_temp_c, ..o });
                // A daemon that could not be stopped may still be running
                // during the next run, so the run that left it fails too.
                let o = match (o, stop(kind).await) {
                    (o, Ok(())) => o,
                    (Ok(_), Err(c)) => Err(format!("cleanup: {c}")),
                    (Err(e), Err(c)) => Err(format!("{}; cleanup: {c}", e.trim())),
                };
                match o {
                    Ok(o) => {
                        println!(
                            "{:.2}s, {} best routes{}, peak RSS {} MiB, CPU {:.1}s {}",
                            o.converge.as_secs_f64(),
                            o.best_routes,
                            if o.stable { "" } else { " (still changing)" },
                            o.peak_rss_kib / 1024,
                            o.cpu_secs,
                            o.extra
                        );
                        results.push(o);
                    }
                    Err(e) => {
                        let e = e.trim().to_string();
                        println!("FAILED: {e}");
                        failures.push(Failure {
                            daemon: label(&args, kind),
                            peers,
                            run: r + 1,
                            error: e,
                        });
                    }
                }
            }
        }
    }

    let cooling = Cooling {
        min_secs: args.cooldown_secs,
        max_secs: args.cooldown_max_secs,
        idle_c,
        power,
    };
    let report = render(&results, &failures, args.runs, &cooling);
    println!("\n{report}");
    std::fs::write(args.work_dir.join("results.md"), report).map_err(|e| e.to_string())?;
    if !failures.is_empty() {
        eprintln!(
            "error: {} of {} runs failed; see the report",
            failures.len(),
            failures.len() + results.len()
        );
    }
    Ok(failures.is_empty())
}

/// The daemons `--daemons` names, or the mode's default; each must be one
/// the mode runs.
fn kinds(mode: Mode, names: Option<&[String]>) -> Res<Vec<Kind>> {
    let allowed: &[Kind] = match mode {
        Mode::Inbound => &Kind::INBOUND,
        Mode::Outbound => &Kind::OUTBOUND,
        Mode::Reference => &Kind::REFERENCE,
    };
    let Some(names) = names else {
        return Ok(allowed.to_vec());
    };
    names
        .iter()
        .map(|d| {
            let k = Kind::parse(d)?;
            if allowed.contains(&k) {
                Ok(k)
            } else {
                Err(format!("{d} does not run in {mode:?} mode"))
            }
        })
        .collect()
}

/// The `max_peers` fullest collector peers' tables, and each one's UPDATEs
/// (then End-of-RIB and its sentinel), built once so every daemon gets the
/// same bytes.
#[allow(clippy::type_complexity)]
fn load_workload(
    mrt: &Path,
    max_peers: usize,
    routes_per_peer: Option<usize>,
) -> Res<(Vec<Vec<RibEntry>>, Vec<Arc<Vec<Vec<u8>>>>)> {
    println!("Parsing {} …", mrt.display());
    let table = read_mrt_peer_views(mrt, max_peers, Window::ALL).map_err(|e| e.to_string())?;
    if table.len() < max_peers {
        return Err(format!(
            "the dump has {} collector peers with IPv4 routes; --peers asks for {max_peers}",
            table.len()
        ));
    }
    let mut views: Vec<Vec<RibEntry>> = Vec::with_capacity(max_peers);
    for (i, (peer_index, mut v)) in table.into_iter().enumerate() {
        if let Some(n) = routes_per_peer {
            v.truncate(n);
        }
        for e in &mut v {
            e.attrs = aspath::prepend_as(&e.attrs, loader_as(i)).ok_or_else(|| {
                format!(
                    "view {i}: truncated attributes for {}/{}",
                    e.prefix, e.prefix_len
                )
            })?;
        }
        println!(
            "  view {i}: collector peer {peer_index}, {} prefixes",
            v.len()
        );
        views.push(v);
    }
    check_first_as(&views)?;
    // Built once: the same bytes for every daemon.
    let msgs: Vec<Arc<Vec<Vec<u8>>>> = views
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut m = build_update_messages(v).messages;
            m.push(end_of_rib_ipv4());
            m.extend(sentinel_update(i));
            Arc::new(m)
        })
        .collect();
    Ok((views, msgs))
}

/// Every route of view `i` must start its `AS_PATH` with peer `i`'s AS, as
/// a real eBGP neighbour's do, or a daemon that makes RFC 4271 §6.3's
/// first-AS check discards it.
fn check_first_as(views: &[Vec<RibEntry>]) -> Res<()> {
    for (i, v) in views.iter().enumerate() {
        if let Some(e) = v
            .iter()
            .find(|e| aspath::first_as(&e.attrs) != Some(loader_as(i)))
        {
            return Err(format!(
                "view {i}: {}/{} does not start its AS_PATH with the peer's AS {}",
                e.prefix,
                e.prefix_len,
                loader_as(i)
            ));
        }
    }
    Ok(())
}

/// Waits before a run: `--cooldown-secs`, then until the CPU package is within
/// [`COOLDOWN_MARGIN_C`] of `idle_c`, up to `--cooldown-max-secs` in all.
/// Returns the temperature the run starts at.
async fn cool_down(args: &Args, idle_c: Option<f64>) -> Option<f64> {
    let started = Instant::now();
    sleep(Duration::from_secs(args.cooldown_secs)).await;
    let limit = Duration::from_secs(args.cooldown_max_secs.max(args.cooldown_secs));
    loop {
        let now = package_temp_c();
        let cool = match (now, idle_c) {
            (Some(t), Some(idle)) => is_cool(t, idle),
            _ => true,
        };
        if cool || started.elapsed() >= limit {
            return now;
        }
        sleep(Duration::from_secs(1)).await;
    }
}

fn is_cool(temp_c: f64, idle_c: f64) -> bool {
    temp_c <= idle_c + COOLDOWN_MARGIN_C
}

/// The CPU package temperature, from the `x86_pkg_temp` thermal zone.
#[allow(clippy::cast_precision_loss)]
fn package_temp_c() -> Option<f64> {
    std::fs::read_dir("/sys/class/thermal")
        .ok()?
        .flatten()
        .find(|z| {
            std::fs::read_to_string(z.path().join("type")).is_ok_and(|t| t.trim() == "x86_pkg_temp")
        })
        .and_then(|z| std::fs::read_to_string(z.path().join("temp")).ok())
        .and_then(|t| t.trim().parse::<i64>().ok())
        .map(|milli| milli as f64 / 1000.0)
}

/// How runs were cooled, and the CPU's power settings, for the report.
struct Cooling {
    min_secs: u64,
    max_secs: u64,
    idle_c: Option<f64>,
    power: String,
}

/// The cpufreq governor and energy/performance preference (EPP) of the CPUs,
/// e.g. `governor powersave, EPP performance`. They change single-threaded
/// speed severalfold (ironbgpd took 2.6 times as long under EPP
/// `balance_performance` as under `performance`), so every report names them.
fn cpu_power_settings() -> String {
    let distinct = |file: &str| -> String {
        let mut values: BTreeSet<String> = BTreeSet::new();
        if let Ok(dir) = std::fs::read_dir("/sys/devices/system/cpu") {
            for cpu in dir.flatten() {
                if let Ok(v) = std::fs::read_to_string(cpu.path().join("cpufreq").join(file)) {
                    values.insert(v.trim().to_string());
                }
            }
        }
        if values.is_empty() {
            "unknown".into()
        } else {
            values.into_iter().collect::<Vec<_>>().join("/")
        }
    };
    format!(
        "governor {}, EPP {}",
        distinct("scaling_governor"),
        distinct("energy_performance_preference")
    )
}

async fn one_run(
    args: &Args,
    kind: Kind,
    peers: usize,
    run: u32,
    msgs: &[Arc<Vec<Vec<u8>>>],
    views: &[Vec<RibEntry>],
) -> Res<Outcome> {
    stop(kind).await?;
    // One directory per run, so a failed run's configs and logs are kept.
    let dir = args
        .work_dir
        .join(format!("{kind:?}-{peers}p-run{run}").to_lowercase());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    ensure_port_free(args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST), kind.port()).await?;
    start(args, kind, peers, &dir).await?;
    let outcome = measure(args, kind, peers, msgs, views).await;
    // The container's output, whatever happened (it is kept until `stop`).
    if kind != Kind::Ironbgpd {
        save_container_log(kind.container(), &dir).await;
    }
    outcome
}

async fn measure(
    args: &Args,
    kind: Kind,
    peers: usize,
    msgs: &[Arc<Vec<Vec<u8>>>],
    views: &[Vec<RibEntry>],
) -> Res<Outcome> {
    wait_ready(kind).await?;
    configure(kind).await?;
    // Only now: FRR's daemons start with `-d`, and until the control
    // interface answers, the `bgpd` found may be the parent that forks the
    // daemon and exits.
    let pids = wait_pids(kind, kind.process()).await?;

    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    let bgp = SocketAddr::from((addr, kind.port()));
    let mut loaders = Vec::new();
    for i in 0..peers {
        loaders.push(connect_retry(i, bgp).await?);
    }
    let cpu0: f64 = pids.iter().map(|&p| proc_cpu(p).unwrap_or(0.0)).sum();
    let timeout = Duration::from_secs(args.timeout_secs);
    let progress = Progress::default();

    let start = Instant::now();
    // One deadline for the whole convergence, sends and queries alike: a
    // control query that stalls under load is abandoned at the deadline too
    // (its `docker exec` killed; `stop` then removes the container).
    let sends = futures::future::join_all(
        loaders
            .iter()
            .zip(msgs)
            .map(|(l, m)| l.send_all(Arc::clone(m), timeout)),
    );
    let sends = async {
        for r in sends.await {
            r.map_err(|e| format!("send: {e}"))?;
        }
        Ok(())
    };
    let mut probe = Probe {
        kind,
        peers,
        gate: TableGate::default(),
    };
    let converge = timeout_at(
        (start + timeout).into(),
        converge(
            peers,
            sends,
            &mut probe,
            || exited(kind, &pids),
            &progress,
            start,
        ),
    )
    .await
    .map_err(|_| {
        format!(
            "not converged after {timeout:?}: {}",
            progress.describe(peers)
        )
    })??;
    if let Some(e) = exited(kind, &pids) {
        return Err(e);
    }
    let cpu: f64 = pids
        .iter()
        .map(|&p| proc_cpu(p).unwrap_or(0.0))
        .sum::<f64>()
        - cpu0;
    let peak: u64 = pids
        .iter()
        .map(|&p| proc_status(p, "VmHWM:").unwrap_or(0))
        .sum();
    let best = table_size(kind).await?;
    sleep(Duration::from_secs(2)).await;
    let best_later = table_size(kind).await?;
    if let Some(e) = incomplete(best_later, distinct_prefixes(&views[..peers])) {
        return Err(e);
    }
    let extra = extra_note(kind, &pids).await;
    Ok(Outcome {
        daemon: label(args, kind),
        peers,
        prefixes_sent: views[..peers].iter().map(|v| v.len() as u64).sum(),
        converge,
        best_routes: best_later,
        stable: best == best_later,
        peak_rss_kib: peak,
        cpu_secs: cpu,
        extra,
        start_temp_c: None,
    })
}

/// The report's note on a run: FRR's zebra peak, and how many processes a
/// daemon's figures sum.
async fn extra_note(kind: Kind, pids: &[u32]) -> String {
    let mut extra = String::new();
    if kind == Kind::Frr
        && let Ok(z) = wait_pids(kind, "zebra").await
    {
        let _ = write!(
            extra,
            "(zebra peak {} MiB)",
            z.iter()
                .map(|&p| proc_status(p, "VmHWM:").unwrap_or(0))
                .sum::<u64>()
                / 1024
        );
    }
    if pids.len() > 1 {
        let _ = write!(
            extra,
            "({} {} processes, summed)",
            pids.len(),
            kind.process()
        );
    }
    extra
}

/// The share of the distinct prefixes sent that a daemon's table must hold
/// for its run to count. The daemons apply different RFC rules to the same
/// input and keep slightly different tables (under 0.01 % apart on a full
/// table, HEADTOHEAD.md); one that keeps far fewer has not taken the
/// workload in, however quickly its sentinels arrived.
const MIN_TABLE_SHARE: f64 = 0.99;

/// The distinct prefixes in `views`, with one sentinel per view: what a
/// daemon that accepts the workload holds, give or take its RFC rules.
fn distinct_prefixes(views: &[Vec<RibEntry>]) -> u64 {
    let set: std::collections::HashSet<(Ipv4Addr, u8)> = views
        .iter()
        .flatten()
        .map(|e| (e.prefix, e.prefix_len))
        .chain((0..views.len()).map(|i| (sentinel(i), 32)))
        .collect();
    set.len() as u64
}

/// Why a run whose daemon ends with `best` routes of `distinct` distinct
/// prefixes sent cannot count, if it cannot.
fn incomplete(best: u64, distinct: u64) -> Option<String> {
    #[allow(clippy::cast_precision_loss)]
    let short = (best as f64) < distinct as f64 * MIN_TABLE_SHARE;
    short.then(|| {
        format!(
            "the daemon holds {best} routes of the {distinct} distinct prefixes sent \
             (under {:.0} %): it did not take the workload in; see daemon.log",
            MIN_TABLE_SHARE * 100.0
        )
    })
}

/// Why the run cannot go on, if one of `pids` (the BGP processes this run
/// started) has exited.
fn exited(kind: Kind, pids: &[u32]) -> Option<String> {
    pids.iter().find(|&&p| !is_alive(p)).map(|p| {
        format!(
            "the {} process (pid {p}) exited during the run; its output is in daemon.log",
            kind.process()
        )
    })
}

/// What the polls saw last, for the error of a run that does not converge.
#[derive(Default)]
struct Progress {
    /// Sentinels found by the last lookup.
    present: AtomicUsize,
    /// Lookups made.
    lookups: AtomicUsize,
    /// The table size the last gated poll read (Holo), plus one; 0: none.
    table: AtomicU64,
}

impl Progress {
    fn describe(&self, peers: usize) -> String {
        let mut s = format!(
            "{} of {peers} sentinels in the table at the last of {} lookups",
            self.present.load(Ordering::Relaxed),
            self.lookups.load(Ordering::Relaxed)
        );
        if let Some(t) = self.table.load(Ordering::Relaxed).checked_sub(1) {
            let _ = write!(s, ", table size {t}");
        }
        s
    }
}

/// One poll of the daemon under test.
trait Poll {
    /// How many sentinels its table holds, or `None` if this poll did not
    /// look (Holo, while its table is still growing). `sends_done`: every
    /// peer has written all its UPDATEs.
    async fn present(&mut self, sends_done: bool, progress: &Progress) -> Res<Option<usize>>;
}

/// Holds Holo's sentinel lookups, which walk its Loc-RIB (see
/// [`parse::sentinel_script`]), until the peers have sent everything and the
/// table size (an O(1) read) has stopped growing between two polls; until
/// then, polls read only the size. Every other daemon is looked up on every
/// poll.
#[derive(Default)]
struct TableGate {
    last: Option<u64>,
}

impl TableGate {
    /// Whether to look up the sentinels after a poll that read `size`.
    fn open(&mut self, size: u64, sends_done: bool) -> bool {
        let steady = self.last == Some(size);
        self.last = Some(size);
        sends_done && steady
    }
}

struct Probe {
    kind: Kind,
    peers: usize,
    gate: TableGate,
}

impl Poll for Probe {
    async fn present(&mut self, sends_done: bool, progress: &Progress) -> Res<Option<usize>> {
        if self.kind == Kind::Holo {
            let size = table_size(self.kind).await?;
            progress.table.store(size + 1, Ordering::Relaxed);
            if !self.gate.open(size, sends_done) {
                return Ok(None);
            }
        }
        sentinels_present(self.kind, self.peers).await.map(Some)
    }
}

/// Runs `sends` (every peer's UPDATEs) and polls until the daemon's table
/// holds every sentinel; the time from `start`. Fails as soon as `exited`
/// reports a BGP process gone, rather than at the deadline. The caller
/// bounds the whole of it.
async fn converge(
    peers: usize,
    sends: impl Future<Output = Res<()>>,
    probe: &mut impl Poll,
    exited: impl Fn() -> Option<String>,
    progress: &Progress,
    start: Instant,
) -> Res<Duration> {
    tokio::pin!(sends);
    let mut sends_done = false;
    loop {
        tokio::select! {
            r = &mut sends, if !sends_done => {
                r?;
                sends_done = true;
            }
            () = sleep(POLL) => {
                if let Some(e) = exited() {
                    return Err(e);
                }
                match probe.present(sends_done, progress).await {
                    Ok(None) => {}
                    Ok(Some(n)) => {
                        progress.present.store(n, Ordering::Relaxed);
                        progress.lookups.fetch_add(1, Ordering::Relaxed);
                        if n == peers {
                            return Ok(start.elapsed());
                        }
                    }
                    // A query that fails because the daemon has just died
                    // says so, not only that the query failed.
                    Err(e) => return Err(exited().unwrap_or(e)),
                }
            }
        }
    }
}

/// The daemon and version, as the report names it.
fn label(args: &Args, kind: Kind) -> String {
    let tag = |image: &str| image.rsplit(':').next().unwrap_or("?").to_string();
    match kind {
        Kind::Ironbgpd => format!("ironbgpd ({})", short_git_rev()),
        Kind::Bird => format!("BIRD {}", tag(&args.bird_image)),
        Kind::Frr => format!(
            "FRR {}{}",
            tag(&args.frr_image),
            args.frr_input_queue_limit
                .map(|n| format!(", input-queue-limit {n}"))
                .unwrap_or_default()
        ),
        Kind::Gobgp => format!("GoBGP {}", tag(&args.gobgp_image)),
        Kind::Openbgpd => format!("OpenBGPD {}", tag(&args.openbgpd_image)),
        Kind::Rustybgp => format!("RustyBGP {}", tag(&args.rustybgp_image)),
        Kind::Holo => format!("Holo {}", tag(&args.holo_image)),
        Kind::Exabgp => format!("ExaBGP {}", tag(&args.exabgp_image)),
    }
}

// ── Daemon lifecycle ─────────────────────────────────────────────────────────

async fn start(args: &Args, kind: Kind, peers: usize, dir: &Path) -> Res<()> {
    let setup = Setup {
        addr: args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST),
        peers,
        frr_input_queue_limit: args.frr_input_queue_limit,
    };
    launch(args, kind, dir, &configs::files(kind, &setup)).await
}

/// Writes `files` into `dir` and starts `kind` from them: the ironbgpd
/// child, or its container.
async fn launch(args: &Args, kind: Kind, dir: &Path, files: &[configs::File]) -> Res<()> {
    let mounts = write_files(dir, files)?;
    start_process(args, kind, dir, &mounts).await
}

/// Where a written file is mounted in the daemon's container: its name in
/// the run's directory, and its path inside.
pub type Mount = (&'static str, &'static str);

/// Writes a daemon's files into `dir`; their container mounts.
fn write_files(dir: &Path, files: &[configs::File]) -> Res<Vec<Mount>> {
    for f in files {
        std::fs::write(dir.join(f.name), &f.text).map_err(|e| e.to_string())?;
        if Path::new(f.name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sh"))
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join(f.name), std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(files
        .iter()
        .filter_map(|f| f.mount.map(|m| (f.name, m)))
        .collect())
}

/// Starts `kind` from the files already in `dir`: the ironbgpd child, or
/// its container with `mounts`.
async fn start_process(args: &Args, kind: Kind, dir: &Path, mounts: &[Mount]) -> Res<()> {
    let abs = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    if kind == Kind::Ironbgpd {
        let log = std::fs::File::create(dir.join("daemon.log")).map_err(|e| e.to_string())?;
        let child = std::process::Command::new(&args.ironbgpd_bin)
            .arg(abs.join("ironbgpd.toml"))
            .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|e| format!("ironbgpd: {e}"))?;
        // Kept so `wait_pids` measures this process and `stop` can kill
        // *and reap* it.
        *IRONBGPD.lock().expect("lock") = Some(child);
        return Ok(());
    }
    // Not `--rm`: a container whose daemon exits stays until `stop`, so its
    // output can be saved.
    let mut c = Command::new("docker");
    c.args(["run", "-d", "--network", "host", "--name", kind.container()]);
    run_container(args, kind, c, &abs, mounts).await
}

/// Completes `c`, a `docker run` with its name and network given, with what
/// `kind` needs, and runs it with `mounts` from `dir` (an absolute path).
async fn run_container(
    args: &Args,
    kind: Kind,
    mut c: Command,
    dir: &Path,
    mounts: &[Mount],
) -> Res<()> {
    match kind {
        // FRR's daemons refuse to start without these. `bgp no-rib` keeps
        // BGP routes out of zebra, so nothing is installed in the host's
        // tables (and nothing else is configured).
        Kind::Frr => {
            c.args(["--cap-add", "NET_ADMIN", "--cap-add", "SYS_ADMIN"]);
        }
        // Holo installs every best route in the kernel and turns forwarding
        // on at startup, with no setting to stop it. Docker's default
        // capabilities leave out NET_ADMIN and mount /proc/sys read-only, so
        // in the host's network namespace both fail and change nothing.
        Kind::Holo => {
            c.args(["--cap-drop", "NET_ADMIN", "-e", HOLO_LOG]);
        }
        Kind::Exabgp => {
            let bind = format!(
                "exabgp_tcp_bind={}",
                args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST)
            );
            for e in outbound::EXABGP_ENV.iter().copied().chain([bind.as_str()]) {
                c.args(["-e", e]);
            }
        }
        _ => {}
    }
    for (name, mount) in mounts {
        c.arg("-v")
            .arg(format!("{}/{name}:{mount}:ro", dir.display()));
    }
    c.arg(image(args, kind));
    if kind == Kind::Ironbgpd {
        c.args(reference::IRONBGPD_COMMAND);
    }
    run_ok(c).await
}

/// holod's log filter: warnings and errors, as `BIRD's` `log stderr { warning,
/// error, fatal }`, without holo-routing's netlink errors, one per best route
/// whose kernel installation fails (see `start`).
const HOLO_LOG: &str = "RUST_LOG=holo=warn,holo_routing::netlink=off";

fn image(args: &Args, kind: Kind) -> &str {
    match kind {
        // The other modes run ironbgpd as a child process, not from an image.
        Kind::Ironbgpd => &args.ironbgpd_image,
        Kind::Bird => &args.bird_image,
        Kind::Frr => &args.frr_image,
        Kind::Gobgp => &args.gobgp_image,
        Kind::Openbgpd => &args.openbgpd_image,
        Kind::Rustybgp => &args.rustybgp_image,
        Kind::Holo => &args.holo_image,
        Kind::Exabgp => &args.exabgp_image,
    }
}

/// Holo takes its running configuration over its northbound interface, not
/// from a file at startup: `holo-cli` commits the generated one. It reports
/// a rejected line on standard error and still exits 0, so any such line
/// fails the run.
async fn configure(kind: Kind) -> Res<()> {
    if kind != Kind::Holo {
        return Ok(());
    }
    let out = bounded(
        Command::new("docker")
            .args([
                "exec",
                kind.container(),
                "holo-cli",
                "--no-pager",
                "--file",
                "/etc/holo-h2h.conf",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await?
    .map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() && !stderr.contains('%') {
        Ok(())
    } else {
        Err(format!("holo-cli --file: {} {}", out.status, stderr.trim()))
    }
}

/// Saves the container's output as `daemon.log` in the run's directory.
async fn save_container_log(container: &str, dir: &Path) {
    if let Ok(Ok(out)) = bounded(
        Command::new("docker")
            .args(["logs", container])
            .kill_on_drop(true)
            .output(),
    )
    .await
    {
        let mut log = out.stdout;
        log.extend(out.stderr);
        let _ = std::fs::write(dir.join("daemon.log"), log);
    }
}

/// The ironbgpd this harness started, if it is running.
static IRONBGPD: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

/// Kills what this run started: the ironbgpd child (killed and reaped),
/// or the container (`docker rm -f` returns once it is gone). Fails if the
/// container could not be removed within [`QUERY_TIMEOUT`], rather than
/// waiting on a Docker that has stopped answering.
async fn stop(kind: Kind) -> Res<()> {
    if kind == Kind::Ironbgpd {
        let child = IRONBGPD.lock().expect("lock").take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    } else {
        let mut cmd = Command::new("docker");
        cmd.args(["rm", "-f", kind.container()]);
        remove_container(cmd, QUERY_TIMEOUT)
            .await
            .map_err(|e| format!("removing {}: {e}", kind.container()))
    }
}

/// Runs `cmd` (a `docker rm -f`), giving up after `limit`: the timed-out
/// client is killed and reaped (`kill_on_drop`) when its future is dropped.
/// A container that is already gone counts as removed: current Docker exits
/// 0 for it, older releases 1 with "No such container".
async fn remove_container(mut cmd: Command, limit: Duration) -> Res<()> {
    let out = tokio::time::timeout(
        limit,
        cmd.stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("no answer within {limit:?}"))?
    .map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() || stderr.contains("No such container") {
        Ok(())
    } else {
        Err(format!("{}: {}", out.status, stderr.trim()))
    }
}

/// The PIDs of the processes named `name` that this run started: the
/// spawned ironbgpd, or the live descendants of `kind`'s container's init
/// process. Never a same-named process elsewhere on the host.
async fn wait_pids(kind: Kind, name: &str) -> Res<Vec<u32>> {
    if kind == Kind::Ironbgpd {
        let pid = IRONBGPD
            .lock()
            .expect("lock")
            .as_ref()
            .map(std::process::Child::id)
            .ok_or("ironbgpd was not started")?;
        return if is_alive(pid) {
            Ok(vec![pid])
        } else {
            Err(format!("ironbgpd (pid {pid}) exited at startup"))
        };
    }
    for _ in 0..300 {
        if let Some(init) = container_pid(kind).await {
            let pids = descendants_named(init, name);
            if !pids.is_empty() {
                return Ok(pids);
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!(
        "no {name} process appeared in {}",
        kind.container()
    ))
}

/// The host PID of the container's init process, while it runs.
async fn container_pid(kind: Kind) -> Option<u32> {
    let out = bounded(
        Command::new("docker")
            .args(["inspect", "-f", "{{.State.Pid}}", kind.container()])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (pid != 0).then_some(pid)
}

/// The live processes named `name` among `root` and its descendants.
fn descendants_named(root: u32, name: &str) -> Vec<u32> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in proc.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(ppid) = proc_ppid(pid) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if is_alive(pid)
            && std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| comm.trim_end() == name)
        {
            found.push(pid);
        }
        stack.extend(children.get(&pid).into_iter().flatten());
    }
    found.sort_unstable();
    found
}

fn proc_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 2..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

async fn wait_ready(kind: Kind) -> Res<()> {
    wait_ready_until(kind, tokio::time::Instant::now() + Duration::from_secs(30)).await
}

/// Retries `probe` every 100 ms until it answers `Ok` or `deadline` passes;
/// the last error otherwise.
async fn wait_answer<F, Fut>(deadline: tokio::time::Instant, mut probe: F) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Res<()>>,
{
    let mut last = String::from("no attempt finished");
    while tokio::time::Instant::now() < deadline {
        match timeout_at(deadline, probe()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => last = e,
            Err(_) => last = "the last attempt was still waiting".into(),
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(last)
}

/// [`wait_ready`] with a caller's deadline: outbound senders loaded by
/// configuration answer only once they have read every route.
async fn wait_ready_until(kind: Kind, deadline: tokio::time::Instant) -> Res<()> {
    wait_ready_with(kind, deadline, || answers(kind)).await
}

/// [`wait_ready_until`] with the control-interface `probe` given.
async fn wait_ready_with<F, Fut>(kind: Kind, deadline: tokio::time::Instant, probe: F) -> Res<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Res<()>>,
{
    let waited = deadline.saturating_duration_since(tokio::time::Instant::now());
    let Err(last) = wait_answer(deadline, probe).await else {
        return Ok(());
    };
    let exited = if kind == Kind::Ironbgpd {
        IRONBGPD
            .lock()
            .expect("lock")
            .as_mut()
            .is_some_and(|c| !matches!(c.try_wait(), Ok(None)))
    } else {
        container_pid(kind).await.is_none()
    };
    Err(format!(
        "{kind:?} control interface never answered within {} s{}: {}",
        waited.as_secs(),
        if exited {
            " (the process exited; its output is in daemon.log)"
        } else {
            ""
        },
        last.trim()
    ))
}

/// Whether the daemon's control interface answers (see
/// [`parse::ready_command`]).
async fn answers(kind: Kind) -> Res<()> {
    if kind == Kind::Ironbgpd {
        return table_size(kind).await.map(|_| ());
    }
    let cmd = parse::ready_command(kind);
    let cmd: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let out = exec(kind, &cmd).await?;
    if parse::ready(kind, &out) {
        Ok(())
    } else {
        Err(out)
    }
}

/// `fut`, abandoned after [`QUERY_TIMEOUT`].
async fn bounded<T>(fut: impl std::future::Future<Output = T>) -> Res<T> {
    tokio::time::timeout(QUERY_TIMEOUT, fut)
        .await
        .map_err(|_| format!("no answer within {QUERY_TIMEOUT:?}"))
}

async fn connect_retry(i: usize, bgp: SocketAddr) -> Res<PeerHandle> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match timeout_at(
            deadline.into(),
            PeerHandle::connect(
                &format!("loader{i}"),
                loader_addr(i),
                bgp,
                loader_as(i),
                90,
                false,
            ),
        )
        .await
        .unwrap_or_else(|_| Err(std::io::Error::other("timed out")))
        {
            Ok(p) => return Ok(p),
            Err(e) if Instant::now() > deadline => return Err(format!("loader{i}: {e}")),
            Err(_) => sleep(Duration::from_millis(250)).await,
        }
    }
}

// ── Queries ──────────────────────────────────────────────────────────────────

/// How many of the peers' sentinel routes the daemon's table holds.
async fn sentinels_present(kind: Kind, peers: usize) -> Res<usize> {
    if kind == Kind::Ironbgpd {
        let mut c = IronbgpClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
        let mut n = 0;
        for i in 0..peers {
            if bounded(c.get_best_route(&format!("{}/32", sentinel(i))))
                .await?
                .map_err(|e| e.to_string())?
                .is_some()
            {
                n += 1;
            }
        }
        return Ok(n);
    }
    // Exact lookups of each sentinel, one `docker exec` per poll.
    let out = exec(kind, &["sh", "-c", &parse::sentinel_script(kind, peers)]).await?;
    Ok(parse::sentinels_in(&out, peers))
}

/// The daemon's table size (see [`parse::table_size`]): best routes, or for
/// `OpenBGPD` and Holo destinations.
async fn table_size(kind: Kind) -> Res<u64> {
    if kind == Kind::Ironbgpd {
        let mut c = IronbgpClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
        let ps = bounded(c.list_peers()).await?.map_err(|e| e.to_string())?;
        return Ok(ps.iter().map(|p| u64::from(p.prefixes_accepted)).sum());
    }
    let cmd = parse::table_size_command(kind);
    let cmd: Vec<&str> = cmd.iter().map(String::as_str).collect();
    parse::table_size(kind, &exec(kind, &cmd).await?)
}

/// Runs `cmd` in the container, killing the `docker exec` if it does not
/// finish within [`QUERY_TIMEOUT`] or the caller gives up on it.
async fn exec(kind: Kind, cmd: &[&str]) -> Res<String> {
    exec_in(kind.container(), cmd).await
}

/// Runs `cmd` in `container`, as [`exec`].
async fn exec_in(container: &str, cmd: &[&str]) -> Res<String> {
    let out = bounded(
        Command::new("docker")
            .arg("exec")
            .arg(container)
            .args(cmd)
            .kill_on_drop(true)
            .output(),
    )
    .await?
    .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn run_ok(mut c: Command) -> Res<()> {
    let out = bounded(c.kill_on_drop(true).output())
        .await?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// Whether `pid` exists and is not a zombie.
fn is_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rfind(')')
            .and_then(|i| stat[i + 2..].split_whitespace().next())
            .is_some_and(|state| state != "Z")
    })
}

/// Waits until nothing listens on `addr:port`, so the peers cannot reach a
/// daemon left over from an earlier run instead of the one under test.
/// Binding is the test; for a port this user may not bind (Holo's 179), the
/// kernel's socket table is read instead.
async fn ensure_port_free(addr: Ipv4Addr, port: u16) -> Res<()> {
    for _ in 0..150 {
        match std::net::TcpListener::bind((addr, port)) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let tables = ["/proc/net/tcp", "/proc/net/tcp6"]
                    .map(|f| std::fs::read_to_string(f).unwrap_or_default());
                if !tables.iter().any(|t| listens_on(t, port)) {
                    return Ok(());
                }
            }
            Err(_) => {}
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("{addr}:{port} is still in use by another process"))
}

/// Whether a `/proc/net/tcp` or `tcp6` table holds a listening socket
/// (state `0A`) on `port`, at any address.
fn listens_on(table: &str, port: u16) -> bool {
    let port = format!(":{port:04X}");
    table.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.get(1).is_some_and(|local| local.ends_with(&port)) && f.get(3) == Some(&"0A")
    })
}

fn proc_status(pid: u32, field: &str) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(field))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[allow(clippy::cast_precision_loss)]
fn proc_cpu(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = stat[stat.rfind(')')? + 2..].split_whitespace().collect();
    let ticks: u64 = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ticks as f64 / 100.0)
}

fn short_git_rev() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The host's primary IPv4 address: the source of its route to 192.0.2.1.
async fn host_address() -> Res<Ipv4Addr> {
    let out = Command::new("ip")
        .args(["-4", "route", "get", "192.0.2.1"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let src = text
        .split_whitespace()
        .skip_while(|w| *w != "src")
        .nth(1)
        .ok_or_else(|| format!("no source address in {text:?}; pass --daemon-addr"))?;
    src.parse()
        .map_err(|_| format!("bad source address {src:?}"))
}

/// ORIGIN IGP, `AS_PATH` of the peer's AS, `NEXT_HOP` 192.0.2.1 (resolvable
/// through the default route; a loopback next hop is not a host address).
fn sentinel_update(i: usize) -> Vec<Vec<u8>> {
    let mut attrs = vec![0x40, 1, 1, 0, 0x40, 2, 6, 2, 1];
    attrs.extend(loader_as(i).to_be_bytes());
    attrs.extend([0x40, 3, 4, 192, 0, 2, 1]);
    build_update_messages(&[RibEntry {
        prefix: sentinel(i),
        prefix_len: 32,
        attrs,
    }])
    .messages
}

// ── Report ───────────────────────────────────────────────────────────────────

/// The results table, then every failed run. "Runs" is successful of
/// requested: a median of fewer runs than asked for says so.
fn render(results: &[Outcome], failures: &[Failure], runs: u32, cooling: &Cooling) -> String {
    let mut s = String::from(
        "| Daemon | Peers | Prefixes sent | Converge (median) | Runs | Best routes | Peak RSS (median) | CPU (median) |\n\
         |---|---|---|---|---|---|---|---|\n",
    );
    let mut seen = BTreeSet::new();
    for o in results {
        let (peers, daemon) = (o.peers, o.daemon.clone());
        if !seen.insert((peers, daemon.clone())) {
            continue;
        }
        let rs: Vec<&Outcome> = results
            .iter()
            .filter(|o| o.peers == peers && o.daemon == daemon)
            .collect();
        let med = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        #[allow(clippy::cast_precision_loss)]
        let _ = writeln!(
            s,
            "| {daemon} | {peers} | {} | {:.2} s ({:.2}–{:.2}) | {} of {runs} | {}{} | {:.0} MiB | {:.1} s |",
            rs[0].prefixes_sent,
            med(rs.iter().map(|o| o.converge.as_secs_f64()).collect()),
            rs.iter()
                .map(|o| o.converge.as_secs_f64())
                .fold(f64::INFINITY, f64::min),
            rs.iter()
                .map(|o| o.converge.as_secs_f64())
                .fold(0.0, f64::max),
            rs.len(),
            rs[0].best_routes,
            if rs.iter().all(|o| o.stable) {
                ""
            } else {
                " (unstable)"
            },
            med(rs.iter().map(|o| o.peak_rss_kib as f64 / 1024.0).collect()),
            med(rs.iter().map(|o| o.cpu_secs).collect()),
        );
    }
    let _ = writeln!(s, "\nCPU power: {}.", cooling.power);
    match cooling.idle_c {
        Some(idle) => {
            let warm: Vec<String> = results
                .iter()
                .filter(|o| o.start_temp_c.is_some_and(|t| !is_cool(t, idle)))
                .map(|o| {
                    format!(
                        "{} × {} peers ({:.0} °C)",
                        o.daemon,
                        o.peers,
                        o.start_temp_c.unwrap_or_default()
                    )
                })
                .collect();
            let _ = writeln!(
                s,
                "\nCool-down: at least {} s before each run, then until the CPU package was \
                 within {COOLDOWN_MARGIN_C:.0} °C of its idle {idle:.0} °C (at most {} s). {}",
                cooling.min_secs,
                cooling.max_secs,
                if warm.is_empty() {
                    "Every run started cool.".to_string()
                } else {
                    format!("Started warmer: {}.", warm.join(", "))
                }
            );
        }
        None => {
            let _ = writeln!(
                s,
                "\nCool-down: {} s before each run (CPU temperature unreadable).",
                cooling.min_secs
            );
        }
    }
    if !failures.is_empty() {
        let _ = writeln!(
            s,
            "\n**{} failed run(s)**, not in the table above:\n",
            failures.len()
        );
        for f in failures {
            let error = f.error.split_whitespace().collect::<Vec<_>>().join(" ");
            let _ = writeln!(
                s,
                "- {} × {} peers, run {}: {error}",
                f.daemon, f.peers, f.run
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This process's CPU time by the kernel's own clock for it.
    fn cpu_clock() -> f64 {
        use nix::time::{ClockId, clock_gettime};
        let t = clock_gettime(ClockId::CLOCK_PROCESS_CPUTIME_ID)
            .expect("clock_gettime(CLOCK_PROCESS_CPUTIME_ID)");
        Duration::from(t).as_secs_f64()
    }

    /// `read`, for this process, lies between the CPU clock just before it
    /// and just after, less what whole ticks leave out: before and after
    /// burning 0.3 s of CPU. No wall time is read: on a busy machine the burn
    /// takes longer, and the figures are the same.
    fn reads_the_cpu_burned(read: impl Fn(u32) -> Option<f64>) -> Result<(), String> {
        // User and system time are each cut to a 10 ms tick.
        const TICKS: f64 = 0.02;
        let check = |when: &str| {
            let before = cpu_clock();
            let got = read(std::process::id()).ok_or("unreadable")?;
            let after = cpu_clock();
            if got < before - TICKS || got > after {
                return Err(format!(
                    "{when}: read {got} s, the CPU clock {before} to {after} s"
                ));
            }
            Ok(after)
        };
        let start = check("before the burn")?;
        while cpu_clock() < start + 0.3 {
            std::hint::spin_loop();
        }
        check("after the burn").map(|_| ())
    }

    #[test]
    fn proc_cpu_reports_cpu_a_process_burned() {
        reads_the_cpu_burned(proc_cpu).unwrap();
    }

    /// Negative controls: a reader stuck at its first figure, and one that
    /// takes a tick for 1 ms, each fail the check.
    #[test]
    fn a_wrong_cpu_reader_is_caught() {
        let first = std::cell::OnceCell::new();
        let stuck = reads_the_cpu_burned(|pid| *first.get_or_init(|| proc_cpu(pid))).unwrap_err();
        assert!(stuck.starts_with("after the burn"), "{stuck}");
        // Before the burn or after it: this process may have used CPU already.
        reads_the_cpu_burned(|pid| proc_cpu(pid).map(|s| s / 10.0)).unwrap_err();
    }

    fn outcome(daemon: &str, peers: usize, secs: u64) -> Outcome {
        Outcome {
            daemon: daemon.into(),
            peers,
            prefixes_sent: 10,
            converge: Duration::from_secs(secs),
            best_routes: 9,
            stable: true,
            peak_rss_kib: 2048,
            cpu_secs: 1.0,
            extra: String::new(),
            start_temp_c: Some(31.0),
        }
    }

    fn cooled() -> Cooling {
        Cooling {
            min_secs: 30,
            max_secs: 300,
            idle_c: Some(30.0),
            power: "governor powersave, EPP performance".into(),
        }
    }

    fn failure(daemon: &str, run: u32, error: &str) -> Failure {
        Failure {
            daemon: daemon.into(),
            peers: 1,
            run,
            error: error.into(),
        }
    }

    /// A run that fails is reported, and the row it belongs to says how
    /// many of the requested runs its median covers.
    #[test]
    fn a_failed_run_is_listed_and_the_row_counts_only_successes() {
        let results = [outcome("BIRD 3.4.1", 1, 3), outcome("BIRD 3.4.1", 1, 1)];
        let failures = [failure("BIRD 3.4.1", 2, "not converged after 900s")];
        let report = render(&results, &failures, 3, &cooled());
        let row = report.lines().find(|l| l.starts_with("| BIRD")).unwrap();
        assert!(row.contains("| 2 of 3 |"), "{row}");
        assert!(report.contains("**1 failed run(s)**"), "{report}");
        assert!(
            report.contains("- BIRD 3.4.1 × 1 peers, run 2: not converged after 900s"),
            "{report}"
        );
    }

    /// Codex's reproduction: every run fails to start. The report must not
    /// be a bare table header.
    #[test]
    fn a_report_with_no_successful_run_still_lists_the_failures() {
        let failures = [
            failure("GoBGP 4.12.0", 1, "docker: Error response\nfrom daemon"),
            failure("GoBGP 4.12.0", 2, "docker: Error response\nfrom daemon"),
        ];
        let report = render(&[], &failures, 2, &cooled());
        assert!(!report.lines().any(|l| l.starts_with("| GoBGP")));
        assert!(report.contains("**2 failed run(s)**"), "{report}");
        assert!(
            report.contains("- GoBGP 4.12.0 × 1 peers, run 1: docker: Error response from daemon"),
            "multi-line errors stay on one line: {report}"
        );
    }

    #[test]
    fn a_report_without_failures_has_no_failure_section() {
        let report = render(&[outcome("ironbgpd (x)", 4, 2)], &[], 1, &cooled());
        assert!(report.contains("| 1 of 1 |"), "{report}");
        assert!(!report.contains("failed"), "{report}");
    }

    /// The report says how runs were cooled and names any run that started
    /// above the margin (the cool-down gave up at its maximum).
    #[test]
    fn the_report_names_runs_that_started_warm() {
        let mut hot = outcome("GoBGP 4.12.0", 8, 30);
        hot.start_temp_c = Some(41.0);
        let report = render(&[outcome("BIRD 3.4.1", 8, 30), hot], &[], 1, &cooled());
        assert!(
            report.contains("within 5 °C of its idle 30 °C (at most 300 s)"),
            "{report}"
        );
        assert!(
            report.contains("Started warmer: GoBGP 4.12.0 × 8 peers (41 °C)."),
            "{report}"
        );

        let cool = render(&[outcome("BIRD 3.4.1", 8, 30)], &[], 1, &cooled());
        assert!(cool.contains("Every run started cool."), "{cool}");
        assert!(
            cool.contains("CPU power: governor powersave, EPP performance."),
            "{cool}"
        );

        let unread = Cooling {
            idle_c: None,
            ..cooled()
        };
        let report = render(&[outcome("BIRD 3.4.1", 8, 30)], &[], 1, &unread);
        assert!(
            report.contains("30 s before each run (CPU temperature unreadable)"),
            "{report}"
        );
    }

    /// A scripted daemon: `answers[i]` is poll `i`'s answer (the last one
    /// repeats); `exit_after` polls, its process is gone.
    struct Scripted {
        answers: Vec<Res<Option<usize>>>,
        polls: std::cell::Cell<usize>,
        sends_seen: Vec<bool>,
    }

    impl Scripted {
        fn new(answers: Vec<Res<Option<usize>>>) -> Self {
            Self {
                answers,
                polls: std::cell::Cell::new(0),
                sends_seen: Vec::new(),
            }
        }
    }

    impl Poll for Scripted {
        async fn present(&mut self, sends_done: bool, _: &Progress) -> Res<Option<usize>> {
            let i = self.polls.get();
            self.polls.set(i + 1);
            self.sends_seen.push(sends_done);
            self.answers[i.min(self.answers.len() - 1)].clone()
        }
    }

    fn never_exits() -> Option<String> {
        None
    }

    #[tokio::test]
    async fn converge_stops_when_every_sentinel_is_present() {
        let progress = Progress::default();
        let mut d = Scripted::new(vec![Ok(Some(0)), Ok(None), Ok(Some(1)), Ok(Some(2))]);
        let t = converge(
            2,
            async { Ok(()) },
            &mut d,
            never_exits,
            &progress,
            Instant::now(),
        )
        .await
        .unwrap();
        assert!(t >= POLL * 4, "{t:?}");
        assert_eq!(d.polls.get(), 4);
        assert_eq!(progress.present.load(Ordering::Relaxed), 2);
        // A poll that did not look (`None`) is not a lookup.
        assert_eq!(progress.lookups.load(Ordering::Relaxed), 3);
        assert!(d.sends_seen.iter().all(|&s| s), "sends finished first");
    }

    /// A daemon that crashes mid-run fails the run at once, with the crash
    /// as its cause, instead of timing out. Negative control: without the
    /// check, this test would poll forever (the outer timeout fails it).
    #[tokio::test]
    async fn a_daemon_that_exits_fails_the_run_with_that_cause() {
        let progress = Progress::default();
        let mut d = Scripted::new(vec![Ok(Some(0))]);
        let polls = std::cell::Cell::new(0);
        let exited = || {
            polls.set(polls.get() + 1);
            (polls.get() > 3).then(|| "the bgpd process (pid 7) exited during the run".to_string())
        };
        let e = tokio::time::timeout(
            Duration::from_secs(10),
            converge(
                1,
                async { Ok(()) },
                &mut d,
                exited,
                &progress,
                Instant::now(),
            ),
        )
        .await
        .expect("fails without waiting for the deadline")
        .unwrap_err();
        assert!(e.contains("exited during the run"), "{e}");
        assert_eq!(d.polls.get(), 3);
    }

    /// A query that fails because the daemon has just died is reported as
    /// the death, not as the query's own error.
    #[tokio::test]
    async fn a_failed_query_after_a_crash_names_the_crash() {
        let progress = Progress::default();
        let mut d = Scripted::new(vec![Err(
            "Error response from daemon: container is not running".into(),
        )]);
        let dead = std::cell::Cell::new(false);
        let exited = || {
            let was = dead.get();
            dead.set(true);
            was.then(|| "the holod process (pid 9) exited during the run".to_string())
        };
        let e = converge(
            1,
            async { Ok(()) },
            &mut d,
            exited,
            &progress,
            Instant::now(),
        )
        .await
        .unwrap_err();
        assert!(e.contains("holod process (pid 9) exited"), "{e}");
        // With the daemon alive, the query's error is the cause.
        let mut d = Scripted::new(vec![Err("no answer within 30s".into())]);
        let e = converge(
            1,
            async { Ok(()) },
            &mut d,
            never_exits,
            &progress,
            Instant::now(),
        )
        .await
        .unwrap_err();
        assert_eq!(e, "no answer within 30s");
    }

    #[tokio::test]
    async fn a_send_error_fails_the_run() {
        let progress = Progress::default();
        let mut d = Scripted::new(vec![Ok(Some(0))]);
        let e = converge(
            1,
            async { Err("send: connection reset by peer".to_string()) },
            &mut d,
            never_exits,
            &progress,
            Instant::now(),
        )
        .await
        .unwrap_err();
        assert!(e.contains("connection reset"), "{e}");
    }

    /// The timeout's cause says how far the daemon got: a daemon that takes
    /// only some peers' tables is distinguishable from one that took none.
    #[tokio::test]
    async fn a_run_that_never_converges_says_how_far_it_got() {
        let progress = Progress::default();
        let mut d = Scripted::new(vec![Ok(Some(1))]);
        let r = tokio::time::timeout(
            Duration::from_millis(450),
            converge(
                2,
                async { Ok(()) },
                &mut d,
                never_exits,
                &progress,
                Instant::now(),
            ),
        )
        .await;
        assert!(r.is_err(), "never converges");
        let why = progress.describe(2);
        assert!(
            why.starts_with("1 of 2 sentinels in the table at the last of "),
            "{why}"
        );
        assert!(!why.contains("table size"), "{why}");
        progress.table.store(1_234 + 1, Ordering::Relaxed);
        assert!(progress.describe(2).ends_with(", table size 1234"));
    }

    /// Holo's Loc-RIB lookups wait until the peers have sent everything and
    /// the table size has held between two polls.
    #[test]
    fn the_table_gate_opens_only_once_sends_are_done_and_the_table_holds() {
        let mut g = TableGate::default();
        assert!(!g.open(10, false));
        assert!(
            !g.open(10, false),
            "steady, but the peers are still sending"
        );
        assert!(!g.open(20, true), "still growing");
        assert!(g.open(20, true));
        assert!(!g.open(21, true), "grew again: closed");
        assert!(g.open(21, true));
    }

    #[test]
    fn listens_on_finds_a_listening_socket_on_the_port_only() {
        // /proc/net/tcp: a listener on 0.0.0.0:179 (00B3), an established
        // connection to port 179 elsewhere (state 01).
        let tcp = concat!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
            "   0: 00000000:00B3 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1\n",
            "   1: 0100007F:9C40 0200007F:00B3 01 00000000:00000000 00:00000000 00000000  1000        0 2\n",
        );
        assert!(listens_on(tcp, 179));
        assert!(!listens_on(tcp, 1179));
        let only_client = tcp
            .lines()
            .filter(|l| !l.contains(" 0A "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!listens_on(&only_client, 179));
    }

    fn entry(a: [u8; 4], len: u8) -> RibEntry {
        RibEntry {
            prefix: Ipv4Addr::from(a),
            prefix_len: len,
            attrs: vec![],
        }
    }

    fn with_path(a: [u8; 4], first: u32) -> RibEntry {
        let mut attrs = vec![0x40, 1, 1, 0, 0x40, 2, 6, 2, 1];
        attrs.extend(first.to_be_bytes());
        RibEntry {
            attrs,
            ..entry(a, 24)
        }
    }

    /// Each peer's paths start with its own AS once prepended; negative
    /// control: a view left as the collector recorded it (or given another
    /// peer's AS) fails the run before it starts.
    #[test]
    fn each_peers_paths_start_with_its_own_as() {
        let raw = |first| {
            vec![
                with_path([192, 0, 2, 0], first),
                with_path([198, 51, 100, 0], first),
            ]
        };
        let prepend = |v: Vec<RibEntry>, asn| -> Vec<RibEntry> {
            v.into_iter()
                .map(|e| RibEntry {
                    attrs: aspath::prepend_as(&e.attrs, asn).unwrap(),
                    ..e
                })
                .collect()
        };
        let good = [
            prepend(raw(64_496), loader_as(0)),
            prepend(raw(64_497), loader_as(1)),
        ];
        assert_eq!(check_first_as(&good), Ok(()));
        let e = check_first_as(&[raw(64_496)]).unwrap_err();
        assert!(
            e.contains("does not start its AS_PATH with the peer's AS 65101"),
            "{e}"
        );
        let swapped = [prepend(raw(64_496), loader_as(1))];
        assert!(check_first_as(&swapped).is_err());
    }

    /// Prefixes two peers both send count once; each peer's sentinel once.
    #[test]
    fn distinct_prefixes_counts_each_prefix_once_with_the_sentinels() {
        let a = vec![entry([192, 0, 2, 0], 24), entry([198, 51, 100, 0], 24)];
        let b = vec![entry([192, 0, 2, 0], 24), entry([192, 0, 2, 0], 25)];
        assert_eq!(distinct_prefixes(std::slice::from_ref(&a)), 3);
        assert_eq!(distinct_prefixes(&[a, b]), 5);
    }

    /// Negative control for the table verdict: a daemon that keeps only its
    /// sentinels (Holo 0.9.0 with replayed paths, whose first AS is not the
    /// peer's) fails the run instead of reading as the fastest. The small
    /// RFC differences between daemons pass.
    #[test]
    fn a_daemon_that_drops_the_table_fails_the_run() {
        let e = incomplete(1, 20_001).unwrap();
        assert!(
            e.contains("holds 1 routes of the 20001 distinct prefixes sent"),
            "{e}"
        );
        assert_eq!(incomplete(1_097_774, 1_097_777), None);
        assert_eq!(incomplete(1_097_779, 1_097_777), None);
        assert!(incomplete(1_086_799, 1_097_777).is_some());
    }

    fn answers_after(
        t0: tokio::time::Instant,
        after: Duration,
    ) -> impl FnMut() -> std::future::Ready<Res<()>> {
        move || {
            std::future::ready(if tokio::time::Instant::now() - t0 >= after {
                Ok(())
            } else {
                Err("not yet".to_string())
            })
        }
    }

    /// A control interface that answers only after 40 s is ready within a
    /// 60 s deadline, and not within 30 s (the fixed wait it replaces).
    #[tokio::test(start_paused = true)]
    async fn wait_answer_waits_until_the_given_deadline() {
        let t0 = tokio::time::Instant::now();
        let probe = answers_after(t0, Duration::from_secs(40));
        assert_eq!(
            wait_answer(t0 + Duration::from_secs(60), probe).await,
            Ok(())
        );
        let t0 = tokio::time::Instant::now();
        let probe = answers_after(t0, Duration::from_secs(40));
        assert_eq!(
            wait_answer(t0 + Duration::from_secs(30), probe).await,
            Err("not yet".to_string())
        );
    }

    /// The readiness wait an outbound sender gets runs to the deadline it
    /// is given: a sender that answers only after 40 s is ready within a
    /// 60 s load deadline (the fixed 30 s wait it replaces would fail it).
    #[tokio::test(start_paused = true)]
    async fn a_slow_starting_sender_is_ready_within_the_load_deadline() {
        let t0 = tokio::time::Instant::now();
        let probe = answers_after(t0, Duration::from_secs(40));
        let r = wait_ready_with(Kind::Bird, t0 + Duration::from_secs(60), probe).await;
        assert_eq!(r, Ok(()));
        assert!(tokio::time::Instant::now() - t0 >= Duration::from_secs(40));
    }

    fn args(extra: &[&str]) -> Args {
        let mut v = vec!["headtohead", "--mrt", "x.gz"];
        v.extend(extra);
        Args::try_parse_from(v).expect("parses")
    }

    /// A zero batch (`chunks(0)` panics), zero runs, peers, routes or
    /// timeout, and a peer count past the address range are refused before
    /// any daemon starts; the defaults and the limits pass.
    #[test]
    fn numeric_options_are_checked_before_anything_starts() {
        assert_eq!(validate(&args(&[])), Ok(()));
        assert_eq!(
            validate(&args(&["--peers", "1,250", "--routes", "1,201326592"])),
            Ok(())
        );
        for bad in [
            &["--batch", "0"][..],
            &["--runs", "0"],
            &["--timeout-secs", "0"],
            &["--routes-per-peer", "0"],
            &["--frr-input-queue-limit", "0"],
            &["--peers", "0"],
            &["--peers", "1,251"],
            &["--routes", "0"],
            &["--routes", "201326593"],
        ] {
            assert!(validate(&args(bad)).is_err(), "{bad:?} passed");
        }
        assert_eq!(
            validate(&args(&["--batch", "0"])),
            Err("--batch must be at least 1".into())
        );
    }

    /// Each mode runs its own daemons by default and refuses the others:
    /// `ExaBGP` keeps no RIB to converge, Holo does not run outbound.
    #[test]
    fn each_mode_runs_only_its_daemons() {
        assert_eq!(kinds(Mode::Inbound, None).unwrap(), Kind::INBOUND.to_vec());
        assert_eq!(
            kinds(Mode::Outbound, None).unwrap(),
            Kind::OUTBOUND.to_vec()
        );
        let names = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            kinds(Mode::Outbound, Some(&names(&["exabgp", "bird"]))).unwrap(),
            vec![Kind::Exabgp, Kind::Bird]
        );
        let e = kinds(Mode::Inbound, Some(&names(&["bird", "exabgp"]))).unwrap_err();
        assert_eq!(e, "exabgp does not run in Inbound mode");
        let e = kinds(Mode::Outbound, Some(&names(&["holo"]))).unwrap_err();
        assert_eq!(e, "holo does not run in Outbound mode");
    }

    #[test]
    fn is_cool_allows_the_margin_and_no_more() {
        assert!(is_cool(35.0, 30.0));
        assert!(!is_cool(35.5, 30.0));
    }

    /// A `docker rm` that never answers fails after the limit instead of
    /// blocking the benchmark, and its client is killed.
    #[tokio::test]
    async fn remove_container_gives_up_on_a_stalled_client() {
        let pidfile = std::env::temp_dir().join(format!("headtohead-stall-{}", std::process::id()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo $$ > \"$1\"; exec sleep 30", "sh"])
            .arg(&pidfile);
        let started = Instant::now();
        let e = remove_container(cmd, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(e.contains("no answer within"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let _ = std::fs::remove_file(&pidfile);
        // `kill -0` fails once the client is gone (killed, then reaped).
        let mut gone = false;
        for _ in 0..100 {
            let alive = std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                gone = true;
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "the timed-out client {} is still running", pid.trim());
    }

    /// A failed removal is reported; a container that is already gone is not
    /// a failure, whichever way the Docker release reports it.
    #[tokio::test]
    async fn remove_container_reports_failure_but_not_a_missing_container() {
        let sh = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let limit = Duration::from_secs(10);
        remove_container(sh("exit 0"), limit).await.unwrap();
        remove_container(
            sh("echo 'Error response from daemon: No such container: x' >&2; exit 1"),
            limit,
        )
        .await
        .unwrap();
        let e = remove_container(
            sh("echo 'Cannot connect to the Docker daemon' >&2; exit 1"),
            limit,
        )
        .await
        .unwrap_err();
        assert!(e.contains("Cannot connect to the Docker daemon"), "{e}");
    }

    /// Two processes with the same name: only the one descended from the
    /// given root is found, as `wait_pid` relies on to measure the daemon
    /// this run started rather than another one already on the host.
    /// `/proc` only, like the harness.
    #[cfg(target_os = "linux")]
    #[test]
    fn descendant_named_ignores_a_same_named_process_outside_the_tree() {
        // An unrelated `sleep`: a child of this test process, not of `tree`.
        let mut outside = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // A shell whose child is another `sleep`.
        let mut tree = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .spawn()
            .unwrap();
        let mut found = None;
        for _ in 0..50 {
            found = descendants_named(tree.id(), "sleep").first().copied();
            if found.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let found = found.expect("the shell's sleep");
        assert_ne!(found, outside.id());
        assert_eq!(proc_ppid(found), Some(tree.id()));
        assert!(descendants_named(tree.id(), "no-such-process").is_empty());
        let _ = std::process::Command::new("kill")
            .arg(found.to_string())
            .status();
        for c in [&mut outside, &mut tree] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
