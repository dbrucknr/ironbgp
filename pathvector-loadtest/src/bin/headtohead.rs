//! `headtohead` — the same full-table workload against `pathvectord`, BIRD,
//! FRR and `GoBGP`.
//!
//! Every daemon gets the same input: `--peers` simulated eBGP peers, each
//! replaying a different collector peer's table from an MRT dump (the
//! fullest ones; peer `i` sends every route whose RIB entry carries the `i`-th
//! fullest Peer Index, RFC 6396 §4.3.4), all at once, followed
//! by End-of-RIB and a sentinel route (`198.18.<i>.1/32`, RFC 2544
//! benchmarking space). The clock starts when the peers start writing
//! (UPDATEs built beforehand) and stops when a poll of the daemon's own
//! table shows every sentinel: each daemon applies one peer's UPDATEs in
//! order, so by then it has taken in every route before it.
//!
//! The replayed routes keep the `AS_PATH` the collector recorded, so its first
//! AS is not the simulated peer's; FRR's default `enforce-first-as` (an
//! optional check, RFC 4271 §6.3 "MAY") would reject them all and is turned
//! off, matching the other three, which do not make the check by default.
//!
//! Configuration is matched as closely as each daemon allows: listen on
//! 127.0.0.1:1179, host networking, passive sessions, import everything,
//! export nothing, no kernel route installation, next hops resolvable
//! through the host's default route. Memory and CPU are read from the BGP
//! process this run started (`/proc/<pid>`): the spawned `pathvectord`, or the
//! `bird`, `bgpd` (FRR's zebra is reported too) or `gobgpd` descended from the
//! run's container, never a same-named process found elsewhere on the host.
//!
//! Before every run the harness waits `--cooldown-secs`, then until the CPU
//! package temperature (`x86_pkg_temp`) is back within 5 °C of the idle
//! temperature it read at startup, up to `--cooldown-max-secs`, so a daemon
//! that runs after a multi-core one does not start on a hot, slower-boosting
//! CPU.
//!
//! A run that fails (a daemon that does not start, a send error, no
//! convergence by `--timeout-secs`, a container that cannot be removed
//! afterwards) is listed in the report, and the command then exits 1.
//!
//! Requires Docker and the images named by `--bird-image`, `--frr-image`,
//! `--gobgp-image`; pathvectord runs from `--pathvectord-bin`. Linux only
//! (host networking, `/proc`).

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use clap::Parser;
use pathvector_client::{DaemonClient, PathvectorClient};
use pathvector_loadtest::peer::PeerHandle;
use pathvector_mrt::{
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
    about = "Full-table workload against pathvectord, BIRD, FRR and GoBGP"
)]
struct Args {
    /// MRT `TABLE_DUMP_V2` file (.mrt or .gz)
    #[arg(long)]
    mrt: PathBuf,

    /// Comma-separated peer counts to run, e.g. 1,4,8
    #[arg(long, default_value = "1,4,8", value_delimiter = ',')]
    peers: Vec<u8>,

    /// Runs per daemon and peer count
    #[arg(long, default_value_t = 3)]
    runs: u32,

    /// Comma-separated daemons: pathvectord,bird,frr,gobgp
    #[arg(
        long,
        default_value = "pathvectord,bird,frr,gobgp",
        value_delimiter = ','
    )]
    daemons: Vec<String>,

    #[arg(long, default_value = "target/release/pathvectord")]
    pathvectord_bin: PathBuf,
    #[arg(long, default_value = "h2h-bird:3.4.1")]
    bird_image: String,
    #[arg(long, default_value = "quay.io/frrouting/frr:10.7.1")]
    frr_image: String,
    #[arg(long, default_value = "h2h-gobgp:4.12.0")]
    gobgp_image: String,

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

type Res<T> = Result<T, String>;

const DAEMON_AS: u32 = 65002;
const PORT: u16 = 1179;
const POLL: Duration = Duration::from_millis(100);
/// The longest one control query (gRPC, `docker exec`) may take.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// How far above its idle temperature the CPU package may be when a run
/// starts.
const COOLDOWN_MARGIN_C: f64 = 5.0;

fn loader_addr(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 0, 2 + u8::try_from(i).expect("at most 250 peers"))
}
fn loader_as(i: usize) -> u32 {
    65101 + u32::try_from(i).expect("peer index")
}
fn sentinel(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(198, 18, u8::try_from(i).expect("peer index"), 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Pathvectord,
    Bird,
    Frr,
    Gobgp,
}

impl Kind {
    fn parse(s: &str) -> Res<Self> {
        match s {
            "pathvectord" => Ok(Self::Pathvectord),
            "bird" => Ok(Self::Bird),
            "frr" => Ok(Self::Frr),
            "gobgp" => Ok(Self::Gobgp),
            _ => Err(format!("unknown daemon {s:?}")),
        }
    }
    fn container(self) -> &'static str {
        match self {
            Self::Pathvectord => "",
            Self::Bird => "h2h-bird",
            Self::Frr => "h2h-frr",
            Self::Gobgp => "h2h-gobgp",
        }
    }
    /// The BGP process's name (`/proc/<pid>/comm`).
    fn process(self) -> &'static str {
        match self {
            Self::Pathvectord => "pathvectord",
            Self::Bird => "bird",
            Self::Frr => "bgpd",
            Self::Gobgp => "gobgpd",
        }
    }
}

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
async fn run(mut args: Args) -> Res<bool> {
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
        "daemons listen on {}:{PORT}",
        args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST)
    );
    let kinds: Vec<Kind> = args
        .daemons
        .iter()
        .map(|d| Kind::parse(d))
        .collect::<Res<_>>()?;
    let max_peers = usize::from(*args.peers.iter().max().ok_or("no --peers")?);
    let (views, msgs) = load_workload(&args.mrt, max_peers)?;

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

/// The `max_peers` fullest collector peers' tables, and each one's UPDATEs
/// (then End-of-RIB and its sentinel), built once so every daemon gets the
/// same bytes.
#[allow(clippy::type_complexity)]
fn load_workload(
    mrt: &Path,
    max_peers: usize,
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
    for (i, (peer_index, v)) in table.into_iter().enumerate() {
        println!(
            "  view {i}: collector peer {peer_index}, {} prefixes",
            v.len()
        );
        views.push(v);
    }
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
    ensure_port_free(args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST)).await?;
    start(args, kind, peers, &dir).await?;
    wait_ready(kind).await?;
    // Only now: FRR's daemons start with `-d`, and until the control
    // interface answers, the `bgpd` found may be the parent that forks the
    // daemon and exits.
    let pid = wait_pid(kind, kind.process()).await?;

    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    let bgp = SocketAddr::from((addr, PORT));
    let mut loaders = Vec::new();
    for i in 0..peers {
        loaders.push(connect_retry(i, bgp).await?);
    }
    let cpu0 = proc_cpu(pid).unwrap_or(0.0);
    let timeout = Duration::from_secs(args.timeout_secs);

    let start = Instant::now();
    // One deadline for the whole convergence, sends and queries alike: a
    // control query that stalls under load is abandoned at the deadline too
    // (its `docker exec` killed; `stop` then removes the container).
    let converge = timeout_at(
        (start + timeout).into(),
        converge(kind, peers, &loaders, msgs, timeout, start),
    )
    .await
    .map_err(|_| format!("not converged after {timeout:?}"))??;
    if !is_alive(pid) {
        return Err(format!(
            "the {} process (pid {pid}) is gone",
            kind.process()
        ));
    }
    let cpu = proc_cpu(pid).unwrap_or(0.0) - cpu0;
    let peak = proc_status(pid, "VmHWM:").unwrap_or(0);
    let best = best_routes(kind, peers).await?;
    sleep(Duration::from_secs(2)).await;
    let best_later = best_routes(kind, peers).await?;
    let mut extra = String::new();
    if kind == Kind::Frr
        && let Ok(z) = wait_pid(kind, "zebra").await
    {
        let _ = write!(
            extra,
            "(zebra peak {} MiB)",
            proc_status(z, "VmHWM:").unwrap_or(0) / 1024
        );
    }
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
/// speed severalfold (pathvectord took 2.6 times as long under EPP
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

/// Sends every peer's UPDATEs and polls until the daemon's table holds every
/// sentinel; the time from `start`. The caller bounds the whole of it.
async fn converge(
    kind: Kind,
    peers: usize,
    loaders: &[PeerHandle],
    msgs: &[Arc<Vec<Vec<u8>>>],
    timeout: Duration,
    start: Instant,
) -> Res<Duration> {
    let sends: Vec<_> = loaders
        .iter()
        .zip(msgs)
        .map(|(l, m)| l.send_all(Arc::clone(m), timeout))
        .collect();
    let send_all = futures::future::join_all(sends);
    tokio::pin!(send_all);
    let mut sends_done = false;
    loop {
        tokio::select! {
            r = &mut send_all, if !sends_done => {
                for x in r {
                    x.map_err(|e| format!("send: {e}"))?;
                }
                sends_done = true;
            }
            () = sleep(POLL) => {
                if sentinels_present(kind, peers).await? == peers {
                    return Ok(start.elapsed());
                }
            }
        }
    }
}

/// The daemon and version, as the report names it.
fn label(args: &Args, kind: Kind) -> String {
    let tag = |image: &str| image.rsplit(':').next().unwrap_or("?").to_string();
    match kind {
        Kind::Pathvectord => format!("pathvectord ({})", short_git_rev()),
        Kind::Bird => format!("BIRD {}", tag(&args.bird_image)),
        Kind::Frr => format!(
            "FRR {}{}",
            tag(&args.frr_image),
            args.frr_input_queue_limit
                .map(|n| format!(", input-queue-limit {n}"))
                .unwrap_or_default()
        ),
        Kind::Gobgp => format!("GoBGP {}", tag(&args.gobgp_image)),
    }
}

// ── Daemon lifecycle ─────────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)] // one config template per daemon
async fn start(args: &Args, kind: Kind, peers: usize, dir: &Path) -> Res<()> {
    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    let abs = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    let docker = |image: &str, mounts: &[(&str, &str)], cmd: &[&str]| {
        let mut c = Command::new("docker");
        c.args([
            "run",
            "-d",
            "--rm",
            "--network",
            "host",
            "--name",
            kind.container(),
        ]);
        if kind == Kind::Frr {
            // FRR's daemons refuse to start without these. `bgp no-rib` keeps
            // BGP routes out of zebra, so nothing is installed in the host's
            // tables (and nothing else is configured).
            c.args(["--cap-add", "NET_ADMIN", "--cap-add", "SYS_ADMIN"]);
        }
        for (host, guest) in mounts {
            c.arg("-v").arg(format!("{}/{host}:{guest}", abs.display()));
        }
        c.arg(image).args(cmd);
        c
    };
    match kind {
        Kind::Pathvectord => {
            let mut s = format!(
                "[daemon]\nlocal_as = {DAEMON_AS}\nbgp_id = \"10.255.255.2\"\nbgp_port = {PORT}\n\
                 grpc_port = 51200\nfib_install = false\n"
            );
            for i in 0..peers {
                let _ = write!(
                    s,
                    "\n[[peers]]\naddress = \"{}\"\nremote_as = {}\nimport_default = \"accept\"\nexport_default = \"reject\"\n",
                    loader_addr(i),
                    loader_as(i)
                );
            }
            std::fs::write(dir.join("pathvectord.toml"), s).map_err(|e| e.to_string())?;
            let log = std::fs::File::create(dir.join("daemon.log")).map_err(|e| e.to_string())?;
            let child = std::process::Command::new(&args.pathvectord_bin)
                .arg(abs.join("pathvectord.toml"))
                .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
                .stderr(Stdio::from(log))
                .spawn()
                .map_err(|e| format!("pathvectord: {e}"))?;
            // Kept so `wait_pid` measures this process and `stop` can kill
            // *and reap* it.
            *PATHVECTORD.lock().expect("lock") = Some(child);
            Ok(())
        }
        Kind::Bird => {
            let mut s = String::from(
                "router id 10.255.255.2;\nlog stderr { warning, error, fatal };\n\
                 protocol device { }\n\
                 # Host routes, so recursive next hops resolve via the default route; nothing exported.\n\
                 protocol kernel { ipv4 { import all; export none; }; learn; }\n\
                 template bgp loader {\n  local ADDR port 1179 as 65002;\n  multihop;\n  passive on;\n\
                 \x20 ipv4 { import all; export none; };\n}\n",
            )
            .replace("ADDR", &addr.to_string());
            for i in 0..peers {
                let _ = writeln!(
                    s,
                    "protocol bgp l{i} from loader {{ neighbor {} as {}; }}",
                    loader_addr(i),
                    loader_as(i)
                );
            }
            std::fs::write(dir.join("bird.conf"), s).map_err(|e| e.to_string())?;
            run_ok(docker(
                &args.bird_image,
                &[("bird.conf", "/etc/bird/bird.conf")],
                &[],
            ))
            .await
        }
        Kind::Frr => {
            let daemons = "bgpd=yes\nvtysh_enable=yes\nzebra_options=\"  -A 127.0.0.1 -s 90000000\"\n\
                           mgmtd_options=\"  -A 127.0.0.1\"\nbgpd_options=\"   -A 127.0.0.1 -p 1179\"\n";
            let mut s = String::from(
                "frr defaults traditional\nhostname h2h\nip nht resolve-via-default\nbgp no-rib\nINPUTQ\
                 route-map DENY deny 10\n!\n\
                 router bgp 65002\n bgp router-id 10.255.255.2\n no bgp ebgp-requires-policy\n\
                 \x20neighbor LOADERS peer-group\n neighbor LOADERS remote-as external\n\
                 \x20neighbor LOADERS passive\n neighbor LOADERS ebgp-multihop 2\n\
                 \x20no neighbor LOADERS enforce-first-as\n",
            )
            .replace(
                "INPUTQ",
                &args
                    .frr_input_queue_limit
                    .map(|n| format!("bgp input-queue-limit {n}\n"))
                    .unwrap_or_default(),
            );
            for i in 0..peers {
                let _ = writeln!(s, " neighbor {} peer-group LOADERS", loader_addr(i));
            }
            s.push_str(" address-family ipv4 unicast\n  neighbor LOADERS route-map DENY out\n exit-address-family\n!\n");
            std::fs::write(dir.join("daemons"), daemons).map_err(|e| e.to_string())?;
            std::fs::write(dir.join("frr.conf"), s).map_err(|e| e.to_string())?;
            std::fs::write(dir.join("vtysh.conf"), "service integrated-vtysh-config\n")
                .map_err(|e| e.to_string())?;
            run_ok(docker(
                &args.frr_image,
                &[
                    ("daemons", "/etc/frr/daemons"),
                    ("frr.conf", "/etc/frr/frr.conf"),
                    ("vtysh.conf", "/etc/frr/vtysh.conf"),
                ],
                &[],
            ))
            .await
        }
        Kind::Gobgp => {
            let mut s = format!(
                "[global.config]\n  as = {DAEMON_AS}\n  router-id = \"10.255.255.2\"\n  port = {PORT}\n\
                 \x20 local-address-list = [\"{addr}\"]\n\
                 [global.apply-policy.config]\n  default-import-policy = \"accept-route\"\n\
                 \x20 default-export-policy = \"reject-route\"\n"
            );
            for i in 0..peers {
                let _ = write!(
                    s,
                    "\n[[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{}\"\n    peer-as = {}\n\
                     \x20 [neighbors.transport.config]\n    passive-mode = true\n    local-address = \"{}\"\n\
                     \x20 [neighbors.ebgp-multihop.config]\n    enabled = true\n    multihop-ttl = 2\n",
                    loader_addr(i),
                    loader_as(i),
                    addr
                );
            }
            std::fs::write(dir.join("gobgpd.conf"), s).map_err(|e| e.to_string())?;
            run_ok(docker(
                &args.gobgp_image,
                &[("gobgpd.conf", "/etc/gobgp/gobgpd.conf")],
                &[],
            ))
            .await
        }
    }
}

/// The pathvectord this harness started, if it is running.
static PATHVECTORD: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

/// Kills what this run started: the pathvectord child (killed and reaped),
/// or the container (`docker rm -f` returns once it is gone). Fails if the
/// container could not be removed within [`QUERY_TIMEOUT`], rather than
/// waiting on a Docker that has stopped answering.
async fn stop(kind: Kind) -> Res<()> {
    if kind == Kind::Pathvectord {
        let child = PATHVECTORD.lock().expect("lock").take();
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

/// The PID of the process named `name` that this run started: the spawned
/// pathvectord, or a live descendant of `kind`'s container's init process.
/// Never a same-named process elsewhere on the host.
async fn wait_pid(kind: Kind, name: &str) -> Res<u32> {
    if kind == Kind::Pathvectord {
        let pid = PATHVECTORD
            .lock()
            .expect("lock")
            .as_ref()
            .map(std::process::Child::id)
            .ok_or("pathvectord was not started")?;
        return if is_alive(pid) {
            Ok(pid)
        } else {
            Err(format!("pathvectord (pid {pid}) exited at startup"))
        };
    }
    for _ in 0..300 {
        if let Some(init) = container_pid(kind).await
            && let Some(pid) = descendant_named(init, name)
        {
            return Ok(pid);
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

/// A live process named `name` among `root` and its descendants.
fn descendant_named(root: u32, name: &str) -> Option<u32> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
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
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if is_alive(pid)
            && std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| comm.trim_end() == name)
        {
            return Some(pid);
        }
        stack.extend(children.get(&pid).into_iter().flatten());
    }
    None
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
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = String::from("no attempt finished");
    while Instant::now() < deadline {
        match timeout_at(deadline.into(), best_routes(kind, 0)).await {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(e)) => last = e,
            Err(_) => last = "the last attempt was still waiting".into(),
        }
        sleep(Duration::from_millis(100)).await;
    }
    let exited = kind == Kind::Pathvectord
        && PATHVECTORD
            .lock()
            .expect("lock")
            .as_mut()
            .is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
    Err(format!(
        "{kind:?} control interface never answered within 30 s{}: {}",
        if exited { " (the process exited)" } else { "" },
        last.trim()
    ))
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
    if kind == Kind::Pathvectord {
        let mut c =
            PathvectorClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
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
    // Exact lookups of each sentinel, one `docker exec` per poll: a query
    // that walks the table (`longer-prefixes`, a `where` filter) would load
    // the daemon being measured on every poll.
    let script: String = (0..peers)
        .map(|i| {
            let p = format!("{}/32", sentinel(i));
            match kind {
                Kind::Bird => format!("birdc show route {p};"),
                Kind::Frr => format!("vtysh -c 'show bgp ipv4 unicast {p}';"),
                Kind::Gobgp => format!("gobgp global rib {p};"),
                Kind::Pathvectord => unreachable!(),
            }
        })
        .collect();
    let out = exec(kind, &["sh", "-c", &format!("{script} true")]).await?;
    let want: BTreeSet<String> = (0..peers).map(|i| sentinel(i).to_string()).collect();
    Ok(want
        .iter()
        .filter(|s| out.contains(&format!("{s}/32")))
        .count())
}

/// Best routes (one per destination) in the daemon's table.
async fn best_routes(kind: Kind, peers: usize) -> Res<u64> {
    let number_after = |text: &str, key: &str| -> Option<u64> {
        let rest = &text[text.find(key)? + key.len()..];
        rest.trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    match kind {
        Kind::Pathvectord => {
            let mut c =
                PathvectorClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
            let ps = bounded(c.list_peers()).await?.map_err(|e| e.to_string())?;
            let _ = peers;
            Ok(ps.iter().map(|p| u64::from(p.prefixes_accepted)).sum())
        }
        Kind::Bird => {
            // "N of M routes for K networks in table master4"
            let out = exec(kind, &["birdc", "show", "route", "count"]).await?;
            let line = out
                .lines()
                .find(|l| l.contains("master4"))
                .ok_or_else(|| out.clone())?;
            number_after(line, "routes for").ok_or(out)
        }
        Kind::Frr => {
            let out = exec(kind, &["vtysh", "-c", "show bgp ipv4 unicast summary json"]).await?;
            number_after(&out, "\"ribCount\":").ok_or(out)
        }
        Kind::Gobgp => {
            let out = exec(kind, &["gobgp", "global", "rib", "summary"]).await?;
            number_after(&out, "Destination:").ok_or(out)
        }
    }
}

/// Runs `cmd` in the container, killing the `docker exec` if it does not
/// finish within [`QUERY_TIMEOUT`] or the caller gives up on it.
async fn exec(kind: Kind, cmd: &[&str]) -> Res<String> {
    let out = bounded(
        Command::new("docker")
            .arg("exec")
            .arg(kind.container())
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

/// Waits until nothing listens on `addr:PORT`, so the peers cannot reach a
/// daemon left over from an earlier run instead of the one under test.
async fn ensure_port_free(addr: Ipv4Addr) -> Res<()> {
    for _ in 0..150 {
        if std::net::TcpListener::bind((addr, PORT)).is_ok() {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("{addr}:{PORT} is still in use by another process"))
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
        let report = render(&[outcome("pathvectord (x)", 4, 2)], &[], 1, &cooled());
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
            found = descendant_named(tree.id(), "sleep");
            if found.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let found = found.expect("the shell's sleep");
        assert_ne!(found, outside.id());
        assert_eq!(proc_ppid(found), Some(tree.id()));
        assert_eq!(descendant_named(tree.id(), "no-such-process"), None);
        let _ = std::process::Command::new("kill")
            .arg(found.to_string())
            .status();
        for c in [&mut outside, &mut tree] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
