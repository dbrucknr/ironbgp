//! `capacity`: `pathvectord` and `GoBGP` as large route-origination speakers.
//!
//! One daemon under test (DUT) originates N IPv4 prefixes through its own API
//! (`pathvectord` `OriginateRoutes`, `GoBGP` `AddPathStream`) and advertises them
//! over eBGP to one or two BIRD receivers (`--receivers`). Each receiver's table is read from BIRD itself, so
//! the verdicts never rest on the DUT's own account. See the crate README.
//!
//! Phases, per daemon, scale and run:
//!
//! 1. `originate` — the whole set through the API, no session up.
//! 2. `advertise` — both receivers start; time from Established until each
//!    holds exactly N routes.
//! 3. `reset` — receiver 1 restarts its session; time until it holds N again,
//!    while receiver 2 must stay Established with N routes throughout.
//! 4. `burst` — on the full table, announce then withdraw K extra prefixes;
//!    time until both receivers hold N+K, then N.
//! 5. `replay` (pathvectord only) — restart pathvectord with its replay gate,
//!    stream the set back, `CompleteReplay`, time until both receivers hold N;
//!    reports the lowest count each receiver showed meanwhile.
//!
//! Any receiver that does not reach its exact target by the deadline, a
//! session that drops when it should not, or memory falling below the guard
//! fails the run; the same criteria apply to both daemons. The verdicts are
//! pure functions of the recorded readings (`judge_wait`, `judge_undisturbed`),
//! judged by when each reading was taken.

#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Prometheus values arrive as floats.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use pathvector_client::{
    DaemonClient, PathvectorClient,
    types::{NextHopRequirement, Origin, OriginateRouteParams},
};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, process::Command, time::sleep};
use tonic::transport::Channel;

#[allow(
    clippy::all,
    clippy::pedantic,
    dead_code,
    unused_imports,
    non_camel_case_types
)]
mod api {
    include!(concat!(env!("OUT_DIR"), "/api.rs"));
}

use api::{
    AddPathStreamRequest, AsPathAttribute, Attribute, CommunitiesAttribute, Family,
    GetTableRequest, IpAddressPrefix, ListPeerRequest, NextHopAttribute, Nlri, OriginAttribute,
    Path as GoPath, attribute::Attr, go_bgp_service_client::GoBgpServiceClient,
    nlri::Nlri as NlriOneof,
};

type Res<T> = Result<T, String>;

// ── Topology ──────────────────────────────────────────────────────────────────

const DUT_AS: u32 = 65_002;
const DUT_ADDR: Ipv4Addr = Ipv4Addr::LOCALHOST;
const DUT_BGP_PORT: u16 = 1179;
const PV_GRPC_PORT: u16 = 59_372;
const GO_GRPC_PORT: u16 = 59_373;
const PV_METRICS_PORT: u16 = 59_374;
/// Receivers the harness can run; `--receivers` picks how many are used.
const MAX_RECEIVERS: usize = 2;
static RECEIVER_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(MAX_RECEIVERS);

/// Receivers in use in this invocation.
fn receivers() -> usize {
    RECEIVER_COUNT.load(Ordering::Relaxed)
}

fn all_receivers() -> Vec<usize> {
    (0..receivers()).collect()
}
/// Every route carries this one community (65002:666), so all share one
/// attribute set, as a blocking controller's routes do.
const COMMUNITY: u32 = (DUT_AS << 16) | 0x029a;
const NEXT_HOP: &str = "192.0.2.1";
const POLL: Duration = Duration::from_millis(200);

fn receiver_addr(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 0, 2 + u8::try_from(i).expect("few receivers"))
}
fn receiver_port(i: usize) -> u16 {
    1791 + u16::try_from(i).expect("few receivers")
}
fn receiver_as(i: usize) -> u32 {
    65_101 + u32::try_from(i).expect("few receivers")
}
fn receiver_container(i: usize) -> String {
    format!("capacity-r{i}")
}
const GOBGP_CONTAINER: &str = "capacity-gobgp";

// ── Workload ──────────────────────────────────────────────────────────────────

/// The `i`-th prefix of the base set. One in 32 is a /24 (from 128.0.0.0/7),
/// the rest are host routes (/32, from 16.0.0.0 up): roughly a blocklist of
/// hosts plus a shorter denylist.
fn base_prefix(i: u32) -> (Ipv4Addr, u8) {
    if i % 32 == 31 {
        let k = i / 32;
        (Ipv4Addr::from(0x8000_0000_u32 + (k << 8)), 24)
    } else {
        (Ipv4Addr::from(0x1000_0000_u32 + i), 32)
    }
}

/// The `j`-th burst prefix, disjoint from the base set (64.0.0.0 up).
fn burst_prefix(j: u32) -> (Ipv4Addr, u8) {
    (Ipv4Addr::from(0x4000_0000_u32 + j), 32)
}

fn cidr((a, l): (Ipv4Addr, u8)) -> String {
    format!("{a}/{l}")
}

// ── Arguments ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Dut {
    Pathvectord,
    Gobgp,
}

impl Dut {
    fn name(self) -> &'static str {
        match self {
            Dut::Pathvectord => "pathvectord",
            Dut::Gobgp => "gobgp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Phase {
    Advertise,
    Reset,
    Burst,
    Replay,
}

#[derive(Parser)]
#[command(about = "Origination capacity: pathvectord vs GoBGP, two BIRD receivers")]
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// Daemons under test, in order.
    #[arg(long, value_delimiter = ',', default_value = "pathvectord,gobgp")]
    daemons: Vec<Dut>,
    /// Originated prefix counts.
    #[arg(long, value_delimiter = ',', default_value = "1000000,2000000,3000000")]
    scales: Vec<u32>,
    /// Runs per daemon and scale.
    #[arg(long, default_value_t = 2)]
    runs: u32,
    /// Phases after origination (origination always runs).
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "advertise,reset,burst,replay"
    )]
    phases: Vec<Phase>,
    /// Routes per `OriginateRoutes` call / per `AddPathStream` message.
    #[arg(long, default_value_t = 10_000)]
    batch: usize,
    /// Burst sizes, announced and withdrawn on the full table.
    #[arg(long, value_delimiter = ',', default_value = "10000,100000")]
    bursts: Vec<u32>,
    /// Repetitions of each burst size.
    #[arg(long, default_value_t = 3)]
    burst_reps: u32,
    /// Scales at which the burst phase runs.
    #[arg(long, value_delimiter = ',', default_value = "3000000")]
    burst_scales: Vec<u32>,
    /// Scales at which the replay phase runs (pathvectord only).
    #[arg(long, value_delimiter = ',', default_value = "3000000")]
    replay_scales: Vec<u32>,
    /// Deadline for any one wait (origination, a receiver reaching its count).
    #[arg(long, default_value_t = 600)]
    timeout_secs: u64,
    /// Abort a run (killing the daemon) when `MemAvailable` falls below this.
    #[arg(long, default_value_t = 15)]
    min_available_gib: u64,
    /// Receivers offer RFC 8654 Extended Messages (BIRD default: off).
    #[arg(long)]
    extended_messages: bool,
    /// Seconds to idle between runs.
    #[arg(long, default_value_t = 20)]
    pause_secs: u64,
    #[arg(long, default_value = "target/capacity")]
    work_dir: PathBuf,
    #[arg(long, default_value = "target/release/pathvectord")]
    pathvectord_bin: PathBuf,
    #[arg(long, default_value = "h2h-gobgp:4.12.0")]
    gobgp_image: String,
    #[arg(long, default_value = "h2h-bird:3.4.1")]
    bird_image: String,
    /// Downstream receivers (1 or 2).
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=2))]
    receivers: u8,
    /// Bring both receivers up on an empty table before originating, so the
    /// routes go out incrementally as they are originated (no table dump).
    /// The advertise phase then measures origination start to both full.
    #[arg(long)]
    sessions_first: bool,
    /// Harness validation only: expect this many routes more than were sent
    /// in the advertise phase, which must then fail at the deadline.
    #[arg(long, default_value_t = 0, hide = true)]
    expect_extra: u64,
    /// pathvectord's `RUST_LOG`.
    #[arg(long, default_value = "info")]
    daemon_log: String,
    /// An extra `[daemon]` line for pathvectord, such as
    /// `shutdown_mode = "retain"`; repeat for more.
    #[arg(long)]
    daemon_setting: Vec<String>,
}

// ── Process statistics ────────────────────────────────────────────────────────

fn proc_status_kib(pid: u32, field: &str) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    s.lines()
        .find(|l| l.starts_with(field))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// User plus system CPU seconds of `pid`.
#[allow(clippy::cast_precision_loss)]
fn proc_cpu_secs(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ticks as f64 / 100.0)
}

fn mem_available_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    s.lines()
        .find(|l| l.starts_with("MemAvailable:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn proc_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 2..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// A live process named `name` among `root` and its descendants.
fn descendant_named(root: u32, name: &str) -> Option<u32> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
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
        if std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim_end() == name)
        {
            return Some(pid);
        }
        stack.extend(children.get(&pid).into_iter().flatten());
    }
    None
}

async fn container_pid(name: &str) -> Option<u32> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new("docker")
            .args(["inspect", "-f", "{{.State.Pid}}", name])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (pid != 0).then_some(pid)
}

async fn wait_container_process(container: &str, name: &str) -> Res<u32> {
    for _ in 0..300 {
        if let Some(init) = container_pid(container).await
            && let Some(pid) = descendant_named(init, name)
        {
            return Ok(pid);
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("no {name} process appeared in {container}"))
}

// ── Commands ──────────────────────────────────────────────────────────────────

/// Runs `cmd`, failing on a non-zero exit or after `limit`.
async fn run_cmd(mut cmd: Command, limit: Duration) -> Res<String> {
    let out = tokio::time::timeout(
        limit,
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("no answer within {limit:?}"))?
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn docker(args: &[&str]) -> Command {
    let mut c = Command::new("docker");
    c.args(args);
    c
}

async fn remove_container(name: &str) -> Res<()> {
    match run_cmd(docker(&["rm", "-f", name]), Duration::from_secs(60)).await {
        Ok(_) => Ok(()),
        Err(e) if e.contains("No such container") => Ok(()),
        Err(e) => Err(format!("removing {name}: {e}")),
    }
}

// ── Receivers ─────────────────────────────────────────────────────────────────

fn bird_config(i: usize, extended: bool) -> String {
    format!(
        "router id 10.255.255.{rid};\n\
         log stderr {{ info, warning, error, fatal }};\n\
         protocol device {{ }}\n\
         # Host routes, so the recursive next hop resolves via the default route. Nothing exported.\n\
         protocol kernel {{ ipv4 {{ import all; export none; }}; learn; }}\n\
         protocol bgp dut {{\n\
         \x20 local {addr} port {port} as {asn};\n\
         \x20 neighbor {dut} port {dut_port} as {dut_as};\n\
         \x20 multihop;\n\
         \x20 connect delay time 1;\n\
         \x20 connect retry time 5;\n\
         \x20 error wait time 1, 10;\n\
         \x20 enable extended messages {ext};\n\
         \x20 ipv4 {{ import all; export none; }};\n\
         }}\n",
        rid = 11 + i,
        addr = receiver_addr(i),
        port = receiver_port(i),
        asn = receiver_as(i),
        dut = DUT_ADDR,
        dut_port = DUT_BGP_PORT,
        dut_as = DUT_AS,
        ext = if extended { "on" } else { "off" },
    )
}

async fn start_receiver(args: &Args, i: usize, dir: &Path) -> Res<()> {
    let conf = dir.join(format!("bird-r{i}.conf"));
    std::fs::write(&conf, bird_config(i, args.extended_messages)).map_err(|e| e.to_string())?;
    let conf = std::fs::canonicalize(conf).map_err(|e| e.to_string())?;
    let mount = format!("{}:/etc/bird/bird.conf:ro", conf.display());
    let name = receiver_container(i);
    run_cmd(
        docker(&[
            "run",
            "-d",
            "--rm",
            "--network",
            "host",
            "--name",
            &name,
            "-v",
            &mount,
            &args.bird_image,
        ]),
        Duration::from_secs(60),
    )
    .await
    .map(|_| ())
}

/// One reading of a receiver's `dut` protocol.
#[derive(Clone, Debug)]
struct Sample {
    /// When the reading was launched; the state it shows was read no earlier.
    at: Instant,
    /// When the reading returned; the state it shows was read no later.
    /// Verdicts that need an observation to be early (a deadline) use this;
    /// those that need it late (covering a moment) use `at`.
    done: Instant,
    /// BGP state, e.g. "Established", "Active", "Idle"; "?" if unread.
    state: String,
    /// The "Since" column: changes whenever the protocol changes state.
    since: String,
    imported: u64,
    withdraws_received: u64,
    /// Route announcements received (BIRD's "Import updates" received).
    updates_received: u64,
}

impl Sample {
    fn established(&self) -> bool {
        self.state == "Established"
    }
}

fn parse_bird(out: &str, at: Instant, done: Instant) -> Sample {
    let mut s = Sample {
        at,
        done,
        state: "?".into(),
        since: String::new(),
        imported: 0,
        withdraws_received: 0,
        updates_received: 0,
    };
    for line in out.lines() {
        let t = line.trim();
        let words: Vec<&str> = t.split_whitespace().collect();
        if words.first() == Some(&"dut") && words.get(1) == Some(&"BGP") {
            s.since = words.get(4).copied().unwrap_or_default().to_string();
        } else if let Some(rest) = t.strip_prefix("BGP state:") {
            s.state = rest.trim().to_string();
        } else if let Some(rest) = t.strip_prefix("Routes:") {
            s.imported = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = t.strip_prefix("Import updates:") {
            s.updates_received = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = t.strip_prefix("Import withdraws:") {
            s.withdraws_received = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        }
    }
    s
}

/// Reads receiver `i`'s `dut` protocol, returning BIRD's output, or `""`
/// if the read failed (parsed as state `?`).
type Observer =
    Arc<dyn Fn(usize) -> std::pin::Pin<Box<dyn Future<Output = String> + Send>> + Send + Sync>;

fn birdc_observer() -> Observer {
    Arc::new(|i| {
        Box::pin(async move {
            run_cmd(
                docker(&[
                    "exec",
                    &receiver_container(i),
                    "birdc",
                    "show",
                    "protocols",
                    "all",
                    "dut",
                ]),
                Duration::from_secs(10),
            )
            .await
            .unwrap_or_default()
        })
    })
}

/// Polls every receiver until `stop`; samples accumulate per receiver.
struct Monitor {
    samples: Vec<Arc<Mutex<Vec<Sample>>>>,
    stop: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Monitor {
    fn start() -> Self {
        Self::start_with(receivers(), &birdc_observer())
    }

    /// Polls `count` receivers through `observe`. Each reading is stamped
    /// with when it was launched and when it returned.
    fn start_with(count: usize, observe: &Observer) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut samples = Vec::new();
        let mut tasks = Vec::new();
        for i in 0..count {
            let buf = Arc::new(Mutex::new(Vec::new()));
            samples.push(Arc::clone(&buf));
            let stop = Arc::clone(&stop);
            let observe = Arc::clone(observe);
            tasks.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let at = Instant::now();
                    let out = observe(i).await;
                    let done = Instant::now();
                    buf.lock().expect("lock").push(parse_bird(&out, at, done));
                    let spent = at.elapsed();
                    if spent < POLL {
                        sleep(POLL.saturating_sub(spent)).await;
                    }
                }
            }));
        }
        Self {
            samples,
            stop,
            tasks,
        }
    }

    fn since(&self, i: usize, from: Instant) -> Vec<Sample> {
        self.samples[i]
            .lock()
            .expect("lock")
            .iter()
            .filter(|s| s.at >= from)
            .cloned()
            .collect()
    }

    async fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in std::mem::take(&mut self.tasks) {
            let _ = t.await;
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

// ── Memory guard ──────────────────────────────────────────────────────────────

/// Kills the daemon under test if `MemAvailable` falls below the limit.
struct Guard {
    dut_pid: Arc<AtomicU32>,
    tripped: Arc<AtomicBool>,
    min_avail_kib: Arc<AtomicU32>,
}

impl Guard {
    fn start(min_gib: u64) -> Self {
        let dut_pid = Arc::new(AtomicU32::new(0));
        let tripped = Arc::new(AtomicBool::new(false));
        let min_avail_kib = Arc::new(AtomicU32::new(u32::MAX));
        let limit_kib = min_gib * 1024 * 1024;
        {
            let (dut_pid, tripped, min_avail_kib) = (
                Arc::clone(&dut_pid),
                Arc::clone(&tripped),
                Arc::clone(&min_avail_kib),
            );
            tokio::spawn(async move {
                loop {
                    if let Some(avail) = mem_available_kib() {
                        min_avail_kib
                            .fetch_min(u32::try_from(avail).unwrap_or(u32::MAX), Ordering::Relaxed);
                        if avail < limit_kib && !tripped.swap(true, Ordering::Relaxed) {
                            let pid = dut_pid.load(Ordering::Relaxed);
                            eprintln!(
                                "MEMORY GUARD: MemAvailable {} MiB < {} GiB; killing pid {pid}",
                                avail / 1024,
                                limit_kib / 1024 / 1024
                            );
                            if pid != 0 {
                                let _ = std::process::Command::new("kill")
                                    .args(["-9", &pid.to_string()])
                                    .status();
                            }
                        }
                    }
                    sleep(Duration::from_millis(250)).await;
                }
            });
        }
        Self {
            dut_pid,
            tripped,
            min_avail_kib,
        }
    }

    fn check(&self) -> Res<()> {
        if self.tripped.load(Ordering::Relaxed) {
            Err("memory guard tripped: MemAvailable fell below the limit".into())
        } else {
            Ok(())
        }
    }
}

// ── Daemon under test ─────────────────────────────────────────────────────────

#[allow(clippy::large_enum_variant)]
/// Owns a pathvectord process: dropping it kills and reaps the process, so no
/// early return or `?` can leave a daemon running that holds the ports and
/// answers the next run. Dropping a bare `std::process::Child` does neither.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Owns a container by name: dropping it removes the container.
struct ContainerGuard(&'static str);

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", self.0])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// The daemon under test. Dropping it stops the daemon (see the guards).
/// One exists at a time, so the variants' size difference does not matter.
#[allow(clippy::large_enum_variant)]
enum DutHandle {
    Pathvectord {
        child: ChildGuard,
        client: PathvectorClient,
    },
    Gobgp {
        pid: u32,
        _container: ContainerGuard,
        client: GoBgpServiceClient<Channel>,
    },
}

impl DutHandle {
    /// Whether the daemon has exited (or its container's process is gone).
    fn exited(&mut self) -> bool {
        match self {
            DutHandle::Pathvectord { child, .. } => !matches!(child.0.try_wait(), Ok(None)),
            DutHandle::Gobgp { pid, .. } => !Path::new(&format!("/proc/{pid}")).exists(),
        }
    }

    fn pid(&self) -> u32 {
        match self {
            DutHandle::Pathvectord { child, .. } => child.0.id(),
            DutHandle::Gobgp { pid, .. } => *pid,
        }
    }
}

fn pathvectord_config(extra: &[String]) -> String {
    let mut s = format!(
        "[daemon]\nlocal_as = {DUT_AS}\nbgp_id = \"10.255.255.1\"\nbgp_port = {DUT_BGP_PORT}\n\
         grpc_port = {PV_GRPC_PORT}\nmetrics_port = {PV_METRICS_PORT}\nfib_install = false\n\
         # Deployment-like: peers keep our routes across a lost session, and a restart\n\
         # holds the sessions until the controller has replayed (CompleteReplay).\n\
         graceful_restart_time = 300\nreplay_timeout = 120\n"
    );
    for line in extra {
        let _ = writeln!(s, "{line}");
    }
    for i in 0..receivers() {
        let _ = write!(
            s,
            "\n[[peers]]\naddress = \"{}\"\nport = {}\nremote_as = {}\n\
             import_default = \"reject\"\nexport_default = \"accept\"\nconnect_retry_time = 5\n",
            receiver_addr(i),
            receiver_port(i),
            receiver_as(i)
        );
    }
    s
}

fn gobgp_config() -> String {
    let mut s = format!(
        "[global.config]\n  as = {DUT_AS}\n  router-id = \"10.255.255.1\"\n  port = {DUT_BGP_PORT}\n\
         \x20 local-address-list = [\"{DUT_ADDR}\"]\n\
         [global.apply-policy.config]\n  default-import-policy = \"accept-route\"\n\
         \x20 default-export-policy = \"accept-route\"\n"
    );
    for i in 0..receivers() {
        let _ = write!(
            s,
            "\n[[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{}\"\n    peer-as = {}\n\
             \x20 [neighbors.transport.config]\n    local-address = \"{DUT_ADDR}\"\n    remote-port = {}\n\
             \x20 [neighbors.ebgp-multihop.config]\n    enabled = true\n    multihop-ttl = 2\n\
             \x20 [neighbors.timers.config]\n    connect-retry = 5\n",
            receiver_addr(i),
            receiver_as(i),
            receiver_port(i),
        );
    }
    s
}

async fn start_dut(args: &Args, dut: Dut, dir: &Path, log_name: &str) -> Res<DutHandle> {
    match dut {
        Dut::Pathvectord => {
            let conf = dir.join("pathvectord.toml");
            std::fs::write(&conf, pathvectord_config(&args.daemon_setting))
                .map_err(|e| e.to_string())?;
            let log = std::fs::File::create(dir.join(log_name)).map_err(|e| e.to_string())?;
            let child = ChildGuard(
                std::process::Command::new(&args.pathvectord_bin)
                    .arg(&conf)
                    .env("RUST_LOG", &args.daemon_log)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
                    .stderr(Stdio::from(log))
                    .spawn()
                    .map_err(|e| format!("pathvectord: {e}"))?,
            );
            let pid = child.0.id();
            let endpoint = format!("http://127.0.0.1:{PV_GRPC_PORT}");
            for _ in 0..150 {
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    break;
                }
                if let Ok(mut c) = PathvectorClient::connect(endpoint.clone())
                    && let Ok(Ok(_)) =
                        tokio::time::timeout(Duration::from_secs(2), c.list_peers()).await
                {
                    return Ok(DutHandle::Pathvectord { child, client: c });
                }
                sleep(Duration::from_millis(100)).await;
            }
            // Dropping `child` kills and reaps it.
            Err("pathvectord did not answer gRPC within 15 s".into())
        }
        Dut::Gobgp => {
            let conf = dir.join("gobgpd.conf");
            std::fs::write(&conf, gobgp_config()).map_err(|e| e.to_string())?;
            let conf = std::fs::canonicalize(conf).map_err(|e| e.to_string())?;
            let mount = format!("{}:/etc/gobgp/gobgpd.conf:ro", conf.display());
            let api = format!("127.0.0.1:{GO_GRPC_PORT}");
            // Owned before `docker run`, which can create the container and
            // still fail or time out.
            let container = ContainerGuard(GOBGP_CONTAINER);
            run_cmd(
                docker(&[
                    "run",
                    "-d",
                    "--rm",
                    "--network",
                    "host",
                    "--name",
                    GOBGP_CONTAINER,
                    "-v",
                    &mount,
                    &args.gobgp_image,
                    "gobgpd",
                    "-f",
                    "/etc/gobgp/gobgpd.conf",
                    "--pprof-disable",
                    "--api-hosts",
                    &api,
                    "--log-level",
                    "info",
                ]),
                Duration::from_secs(60),
            )
            .await?;
            let pid = wait_container_process(GOBGP_CONTAINER, "gobgpd").await?;
            let endpoint = format!("http://{api}");
            for _ in 0..150 {
                let ch = Channel::from_shared(endpoint.clone())
                    .expect("endpoint")
                    .connect_lazy();
                let mut c = GoBgpServiceClient::new(ch)
                    .max_decoding_message_size(64 << 20)
                    .max_encoding_message_size(64 << 20);
                if let Ok(Ok(_)) =
                    tokio::time::timeout(Duration::from_secs(2), gobgp_rib_count(&mut c)).await
                {
                    return Ok(DutHandle::Gobgp {
                        pid,
                        _container: container,
                        client: c,
                    });
                }
                sleep(Duration::from_millis(100)).await;
            }
            Err("gobgpd did not answer gRPC within 15 s".into())
        }
    }
}

/// Keeps `GoBGP`'s log, then drops the handle, which stops the daemon.
async fn stop_dut(dut: Option<DutHandle>, dir: &Path) {
    if let Some(DutHandle::Gobgp { .. }) = &dut
        && let Ok(out) = run_cmd(docker(&["logs", GOBGP_CONTAINER]), Duration::from_secs(30)).await
    {
        let _ = std::fs::write(dir.join("gobgpd.log"), out);
    }
    drop(dut);
}

async fn gobgp_rib_count(c: &mut GoBgpServiceClient<Channel>) -> Res<u64> {
    c.get_table(GetTableRequest {
        table_type: 1,
        family: Some(Family { afi: 1, safi: 1 }),
        name: String::new(),
    })
    .await
    .map(|r| r.into_inner().num_destination)
    .map_err(|e| e.to_string())
}

fn go_path((addr, len): (Ipv4Addr, u8), withdraw: bool) -> GoPath {
    GoPath {
        nlri: Some(Nlri {
            nlri: Some(NlriOneof::Prefix(IpAddressPrefix {
                prefix_len: u32::from(len),
                prefix: addr.to_string(),
            })),
        }),
        pattrs: vec![
            Attribute {
                attr: Some(Attr::Origin(OriginAttribute { origin: 0 })),
            },
            Attribute {
                attr: Some(Attr::AsPath(AsPathAttribute { segments: vec![] })),
            },
            Attribute {
                attr: Some(Attr::NextHop(NextHopAttribute {
                    next_hop: NEXT_HOP.to_owned(),
                })),
            },
            Attribute {
                attr: Some(Attr::Communities(CommunitiesAttribute {
                    communities: vec![COMMUNITY],
                })),
            },
        ],
        family: Some(Family { afi: 1, safi: 1 }),
        is_withdraw: withdraw,
        ..Default::default()
    }
}

fn pv_route(p: (Ipv4Addr, u8)) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: cidr(p),
        next_hop: NEXT_HOP.to_owned(),
        origin: Origin::Igp,
        communities: vec![COMMUNITY],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        // Rewritten to self toward eBGP, as GoBGP does.
        next_hop_requirement: NextHopRequirement::ExportPolicy,
    }
}

/// Announces (or withdraws) `prefixes` through the daemon's API, `batch` per
/// call or stream message. Returns once the daemon has answered for all.
async fn push(
    dut: &mut DutHandle,
    prefixes: &[(Ipv4Addr, u8)],
    withdraw: bool,
    batch: usize,
) -> Res<()> {
    match dut {
        DutHandle::Pathvectord { client, .. } => {
            for chunk in prefixes.chunks(batch) {
                if withdraw {
                    let n = client
                        .withdraw_originated_routes(chunk.iter().map(|p| cidr(*p)).collect())
                        .await
                        .map_err(|e| format!("WithdrawOriginatedRoutes: {e}"))?;
                    if n as usize != chunk.len() {
                        return Err(format!("withdrew {n} of {}", chunk.len()));
                    }
                } else {
                    let n = client
                        .originate_routes(chunk.iter().map(|p| pv_route(*p)).collect())
                        .await
                        .map(|o| o.count)
                        .map_err(|e| format!("OriginateRoutes: {e}"))?;
                    if n as usize != chunk.len() {
                        return Err(format!("accepted {n} of {}", chunk.len()));
                    }
                }
            }
            Ok(())
        }
        DutHandle::Gobgp { client, .. } => {
            let msgs: Vec<AddPathStreamRequest> = prefixes
                .chunks(batch)
                .map(|chunk| AddPathStreamRequest {
                    table_type: 1,
                    vrf_id: String::new(),
                    paths: chunk.iter().map(|p| go_path(*p, withdraw)).collect(),
                })
                .collect();
            client
                .add_path_stream(tokio_stream::iter(msgs))
                .await
                .map(|_| ())
                .map_err(|e| format!("AddPathStream: {e}"))
        }
    }
}

/// The daemon's own table size, to confirm the API took every route.
async fn dut_table_size(dut: &mut DutHandle) -> Res<u64> {
    match dut {
        DutHandle::Pathvectord { .. } => {
            let m = scrape_metrics().await?;
            metric(&m, "pathvectord_bgp_originated_routes{afi=\"ipv4\"}")
                .map(|v| v as u64)
                .ok_or_else(|| "no originated_routes metric".into())
        }
        DutHandle::Gobgp { client, .. } => gobgp_rib_count(client).await,
    }
}

/// Polls the daemon's own table until it holds exactly `n` routes, no later
/// than `from + deadline`; returns when the answer that showed `n` arrived.
async fn wait_table(
    dut: &mut DutHandle,
    n: u64,
    from: Instant,
    deadline: Duration,
    guard: &Guard,
) -> Res<Instant> {
    wait_count(
        async || dut_table_size(dut).await,
        n,
        from,
        deadline,
        || guard.check(),
    )
    .await
}

/// Polls `query` until it answers exactly `n`. Each query is bounded by the
/// time left, and an answer of `n` that arrives after `from + deadline` fails
/// (the count may have been reached only then), as the receiver waits judge
/// a reading by when it returned. Returns when the matching answer arrived.
async fn wait_count(
    mut query: impl AsyncFnMut() -> Res<u64>,
    n: u64,
    from: Instant,
    deadline: Duration,
    alive: impl Fn() -> Res<()>,
) -> Res<Instant> {
    let end = from + deadline;
    let mut last = None;
    let missed = |last: Option<u64>| match last {
        Some(have) => format!("daemon table holds {have} of {n} at the deadline {deadline:?}"),
        None => format!("daemon table not read by the deadline {deadline:?}"),
    };
    loop {
        alive()?;
        let Some(left) = end.checked_duration_since(Instant::now()) else {
            return Err(missed(last));
        };
        let Ok(have) = tokio::time::timeout(left, query()).await else {
            return Err(missed(last));
        };
        let have = have?;
        let done = Instant::now();
        if have == n {
            return if done > end {
                Err(format!(
                    "daemon table held {n} only in an answer that arrived {:.2} s after the \
                     start, past the deadline {deadline:?}",
                    secs(done - from)
                ))
            } else {
                Ok(done)
            };
        }
        last = Some(have);
        sleep(Duration::from_millis(50)).await;
    }
}

/// UPDATE messages the daemon has sent to receiver `i` (its own counter).
async fn updates_sent(dut: &mut DutHandle, i: usize) -> Option<u64> {
    match dut {
        DutHandle::Pathvectord { .. } => {
            let m = scrape_metrics().await.ok()?;
            metric(
                &m,
                &format!(
                    "pathvectord_bgp_updates_sent_total{{peer=\"{}\"}}",
                    receiver_addr(i)
                ),
            )
            .map(|v| v as u64)
            .or(Some(0))
        }
        DutHandle::Gobgp { client, .. } => {
            let read = async {
                let mut stream = client
                    .list_peer(ListPeerRequest {
                        address: receiver_addr(i).to_string(),
                        enable_advertised: false,
                    })
                    .await
                    .ok()?
                    .into_inner();
                let peer = stream.message().await.ok()??.peer?;
                Some(peer.state?.messages?.sent?.update)
            };
            tokio::time::timeout(Duration::from_secs(30), read)
                .await
                .ok()
                .flatten()
        }
    }
}

async fn scrape_metrics() -> Res<String> {
    let fut = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", PV_METRICS_PORT))
            .await
            .map_err(|e| e.to_string())?;
        s.write_all(b"GET /metrics HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .map_err(|e| e.to_string())?;
        let mut body = String::new();
        s.read_to_string(&mut body)
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(body)
    };
    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .map_err(|_| "metrics: no answer within 30 s".to_string())?
}

fn metric(text: &str, name: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with(name) && l[name.len()..].starts_with(' '))?
        .rsplit(' ')
        .next()?
        .parse()
        .ok()
}

// ── Results ───────────────────────────────────────────────────────────────────

/// Metric name → value, for one run.
type RunMetrics = BTreeMap<String, f64>;

struct RunOutcome {
    dut: Dut,
    scale: u32,
    run: u32,
    metrics: RunMetrics,
    error: Option<String>,
}

struct Stats {
    pid: u32,
    cpu0: f64,
    t0: Instant,
}

impl Stats {
    fn begin(pid: u32) -> Self {
        Self {
            pid,
            cpu0: proc_cpu_secs(pid).unwrap_or(0.0),
            t0: Instant::now(),
        }
    }
    fn cpu(&self) -> f64 {
        proc_cpu_secs(self.pid).unwrap_or(self.cpu0) - self.cpu0
    }
}

#[allow(clippy::cast_precision_loss)]
fn record_mem(m: &mut RunMetrics, pid: u32, prefix: &str) {
    if let Some(rss) = proc_status_kib(pid, "VmRSS:") {
        m.insert(format!("{prefix}.rss_mib"), rss as f64 / 1024.0);
    }
    if let Some(hwm) = proc_status_kib(pid, "VmHWM:") {
        m.insert(format!("{prefix}.peak_mib"), hwm as f64 / 1024.0);
    }
}

// ── Waiting on receivers ──────────────────────────────────────────────────────
//
// The verdicts are pure functions of the recorded readings (`judge_wait`,
// `judge_undisturbed`), judged by when each reading was taken, not by when the
// harness looks at them. The async wrappers only fetch readings and decide how
// long to keep waiting for more.

/// Longest span between two consecutive readings of one receiver, measured by
/// `unobserved`, that still counts as continuous observation. Readings start
/// `POLL` apart and take one `docker exec` (0.2 s apart in total in the
/// 2026-12-02 traces), so five polls allows a slow exec.
const MAX_GAP: Duration = Duration::from_secs(1);

/// The longest the receiver can have gone unobserved between `prev` and
/// `next`. A reading shows the state at some unknown moment between its
/// launch and its return, so `prev` may have seen it as early as `prev.at`
/// and `next` as late as `next.done`. Measuring only the idle time between
/// calls (`next.at - prev.done`) would leave each call's own duration out:
/// one slow reading would cover any span, however long.
fn unobserved(prev: &Sample, next: &Sample) -> Duration {
    next.done.saturating_duration_since(prev.at)
}

/// How long past a deadline to wait for readings that reach it, before
/// treating the observer itself as failed (`docker exec` times out at 10 s).
const OBSERVER_GRACE: Duration = Duration::from_secs(15);

/// What happened at one receiver while waiting for `target` routes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Reached {
    /// First Established reading (of a new session, if `old`).
    established: Option<Instant>,
    /// Launch time of the first reading holding exactly `target`: the time
    /// reported for the phase.
    full: Option<Instant>,
    /// When that reading returned; it must be no later than the deadline.
    full_done: Option<Instant>,
}

/// The outcome of judging the readings recorded so far.
#[derive(Debug, PartialEq, Eq)]
enum Verdict<T> {
    Done(T),
    /// Not decided yet: the readings needed have not been taken.
    Pending,
    Failed(String),
}

/// A receiver's session and counters, read before the action (a reset or a
/// restart) that a verdict follows, so the verdict never depends on a reading
/// of the old session happening to fall inside its own window.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Baseline {
    since: String,
    /// BIRD's "Import updates" received. The counter is cumulative across a
    /// Graceful Restart, while BIRD keeps the stale routes, and starts again
    /// from 0 when BIRD flushes the routes (the 2026-12-02 traces show both).
    updates: u64,
    withdraws: u64,
}

impl Baseline {
    fn of(s: &Sample) -> Self {
        Self {
            since: s.since.clone(),
            updates: s.updates_received,
            withdraws: s.withdraws_received,
        }
    }
}

/// Whether a fresh session's reading `s` proves that `target` announcements
/// were received again since `base` was read. Either the counter grew by
/// `target` over the baseline (it kept counting across a Graceful Restart),
/// or it was seen below the baseline (`zeroed`: BIRD flushed the routes and
/// restarted the counter) and has since reached `target`. If neither is
/// shown, the routes held may be retained stale ones, so it is not proof.
fn resent(s: &Sample, base: u64, zeroed: bool, target: u64) -> bool {
    s.updates_received >= base.saturating_add(target) || (zeroed && s.updates_received >= target)
}

/// What `judge_wait` checks.
struct WaitSpec<'a> {
    target: u64,
    from: Instant,
    deadline: Duration,
    /// Readings of each receiver taken before the reset or restart that
    /// this wait follows (see `Baseline`). Each receiver must first show a
    /// session whose "since" differs from `old[i].since` (it reconnected), and
    /// counts only from then; routes it retained (Graceful Restart) do not
    /// count until that session has sent `target` announcements again.
    old: Option<&'a [Baseline]>,
    /// Allow a session to drop or change before the receiver is full (replay).
    allow_drop: bool,
}

fn offset(s: &Sample, from: Instant) -> f64 {
    secs(s.at.saturating_duration_since(from))
}

/// Judges whether every receiver in `hist` (receiver index, its readings in
/// time order) held exactly `spec.target` routes together by the deadline.
///
/// - A receiver's completion is its first reading holding `target` on an
///   Established (fresh, if `old`) session. A first such reading taken
///   after `from + deadline` fails, however soon it is inspected; one taken in
///   time passes, however late it is inspected.
/// - Once complete, a receiver must keep holding `target` on that same
///   session, with no failed reading and no gap over `MAX_GAP`, up to its
///   first reading at or after the moment the last receiver completed. Until
///   that reading exists the verdict is `Pending`.
/// - Unless `allow_drop`, a session that was Established during the wait must
///   not drop or be replaced (a changed "since") before the receiver is full.
/// - Before completion, failed readings (`?`) are skipped: a receiver that is
///   still starting cannot be read, and completion needs a positive reading.
fn judge_wait(hist: &[(usize, Vec<Sample>)], spec: &WaitSpec) -> Verdict<Vec<Reached>> {
    let target = spec.target;
    let end = spec.from + spec.deadline;
    let mut out = Vec::with_capacity(hist.len());
    // Index of each receiver's completing reading.
    let mut full_at: Vec<Option<usize>> = Vec::with_capacity(hist.len());
    let mut late: Vec<usize> = Vec::new();
    for (i, samples) in hist {
        let i = *i;
        let mut r = Reached::default();
        let mut up_since: Option<&str> = None;
        // The counter seen below its baseline: BIRD restarted it.
        let mut zeroed = false;
        let mut full = None;
        for (j, s) in samples.iter().enumerate() {
            if s.at < spec.from || s.state == "?" {
                continue;
            }
            let fresh = spec.old.is_none_or(|old| s.since != old[i].since);
            let resent = spec.old.is_none_or(|old| {
                zeroed |= s.updates_received < old[i].updates;
                resent(s, old[i].updates, zeroed, target)
            });
            if s.established() && fresh {
                match up_since {
                    None => {
                        r.established = Some(s.at);
                        up_since = Some(&s.since);
                    }
                    Some(u) if u != s.since && !spec.allow_drop => {
                        return Verdict::Failed(format!(
                            "receiver {i}: session dropped (re-established since {}) while \
                             waiting for {target} routes, holding {} at that reading",
                            s.since, s.imported
                        ));
                    }
                    Some(_) => {}
                }
            } else if up_since.is_some() && !spec.allow_drop && !s.established() {
                return Verdict::Failed(format!(
                    "receiver {i}: session dropped ({}) while waiting for {target} routes, \
                     holding {} at that reading",
                    s.state, s.imported
                ));
            }
            if r.established.is_some() && s.established() && fresh && resent && s.imported == target
            {
                // The reading may have seen the table as late as it returned.
                if s.done > end {
                    return Verdict::Failed(format!(
                        "deadline {:?}: receiver {i} first held {target} routes in a reading \
                         that returned {:.2} s after the start",
                        spec.deadline,
                        secs(s.done.saturating_duration_since(spec.from))
                    ));
                }
                r.full = Some(s.at);
                r.full_done = Some(s.done);
                full = Some(j);
                break;
            }
        }
        if full.is_none() && samples.last().is_some_and(|s| s.at > end) {
            // A reading launched after the deadline found the target missed.
            late.push(i);
        }
        full_at.push(full);
        out.push(r);
    }
    if !late.is_empty() {
        return Verdict::Failed(missed_deadline(hist, spec));
    }
    // The latest moment the last receiver can have completed, once all have.
    let all_full = out.iter().map(|r| r.full_done).collect::<Option<Vec<_>>>();
    let common = all_full.as_ref().and_then(|f| f.iter().max().copied());
    let mut confirmed = true;
    for ((i, samples), full) in hist.iter().zip(&full_at) {
        let Some(j) = *full else { continue };
        match judge_held(*i, &samples[j..], spec, common) {
            Verdict::Done(()) => {}
            Verdict::Pending => confirmed = false,
            Verdict::Failed(e) => return Verdict::Failed(e),
        }
    }
    if all_full.is_some() && confirmed {
        Verdict::Done(out)
    } else {
        Verdict::Pending
    }
}

/// The failure for a wait whose deadline passed, with each receiver's last reading.
fn missed_deadline(hist: &[(usize, Vec<Sample>)], spec: &WaitSpec) -> String {
    let detail: Vec<String> = hist
        .iter()
        .map(|(i, samples)| {
            let l = samples.last();
            format!(
                "receiver {i}: {} with {} routes",
                l.map_or("?", |s| s.state.as_str()),
                l.map_or(0, |s| s.imported)
            )
        })
        .collect();
    format!(
        "deadline {:?}: not every receiver reached {} routes ({})",
        spec.deadline,
        spec.target,
        detail.join("; ")
    )
}

/// `held[0]` is receiver `i`'s completing reading. Every later reading up to
/// the first launched at or after `common` (all of them while `common` is
/// unknown) must succeed, leave at most `MAX_GAP` unobserved since the one
/// before (`unobserved`), and still show `target` routes on the same
/// Established session.
/// `Pending` until a reading launched at or after `common` exists, unless
/// `held[0]` is the reading that set `common`.
fn judge_held(i: usize, held: &[Sample], spec: &WaitSpec, common: Option<Instant>) -> Verdict<()> {
    let target = spec.target;
    let first = &held[0];
    let mut prev = first;
    let mut reached_common = common.is_some_and(|c| first.at >= c || first.done == c);
    for s in &held[1..] {
        if reached_common {
            break;
        }
        if unobserved(prev, s) > MAX_GAP {
            return Verdict::Failed(format!(
                "receiver {i}: unobserved from +{:.2} s to +{:.2} s, after it held \
                 {target} routes and before every receiver did",
                offset(prev, spec.from),
                secs(s.done.saturating_duration_since(spec.from))
            ));
        }
        if s.state == "?" {
            return Verdict::Failed(format!(
                "receiver {i}: reading failed at +{:.2} s, after it held {target} routes \
                 and before every receiver did",
                offset(s, spec.from)
            ));
        }
        if !s.established() || s.since != first.since || s.imported != target {
            return Verdict::Failed(format!(
                "receiver {i}: held {target} routes at +{:.2} s, then {} (since {}) with {} \
                 at +{:.2} s, before every receiver held them",
                offset(first, spec.from),
                s.state,
                s.since,
                s.imported,
                offset(s, spec.from)
            ));
        }
        prev = s;
        reached_common = common.is_some_and(|c| s.at >= c);
    }
    if reached_common {
        Verdict::Done(())
    } else {
        Verdict::Pending
    }
}

/// Waits until every receiver in `which` holds exactly `target` routes; see
/// `judge_wait`. Also fails on the memory guard, if the daemon exits, or if
/// the readings stop reaching the deadline (`OBSERVER_GRACE`).
#[allow(clippy::too_many_arguments)]
async fn wait_receivers(
    mon: &Monitor,
    guard: &Guard,
    which: &[usize],
    target: u64,
    from: Instant,
    deadline: Duration,
    old: Option<&[Baseline]>,
    allow_drop: bool,
    dut_pid: u32,
) -> Res<Vec<Reached>> {
    let spec = WaitSpec {
        target,
        from,
        deadline,
        old,
        allow_drop,
    };
    wait_judged(mon, which, &spec, || {
        guard.check()?;
        if Path::new(&format!("/proc/{dut_pid}")).exists() {
            Ok(())
        } else {
            Err("the daemon under test exited".into())
        }
    })
    .await
}

/// Judges `mon`'s readings with `judge_wait` every poll until decided.
/// `alive` fails the wait early (memory guard, daemon exit).
async fn wait_judged(
    mon: &Monitor,
    which: &[usize],
    spec: &WaitSpec<'_>,
    alive: impl Fn() -> Res<()>,
) -> Res<Vec<Reached>> {
    loop {
        alive()?;
        let hist: Vec<(usize, Vec<Sample>)> = which
            .iter()
            .map(|&i| (i, mon.since(i, spec.from)))
            .collect();
        match judge_wait(&hist, spec) {
            Verdict::Done(r) => return Ok(r),
            Verdict::Failed(e) => return Err(e),
            Verdict::Pending => {}
        }
        if spec.from.elapsed() > spec.deadline + OBSERVER_GRACE {
            return Err(format!(
                "deadline {:?}: no receiver reading reached the deadline within \
                 {OBSERVER_GRACE:?} after it (observer stalled)",
                spec.deadline
            ));
        }
        sleep(POLL).await;
    }
}

/// Judges whether receiver `i` stayed Established in the session it had
/// (`since`), with exactly `count` routes and `withdraws` withdrawals
/// received, from its last reading that returned at or before `from` to its
/// first reading launched at or after `to`. Every reading in that span must
/// succeed and leave at most `MAX_GAP` unobserved since the one before
/// (`unobserved`): missing evidence is not evidence of an undisturbed session.
/// `Pending` until a reading launched at or after `to` exists.
fn judge_undisturbed(
    i: usize,
    samples: &[Sample],
    count: u64,
    since: &str,
    withdraws: u64,
    from: Instant,
    to: Instant,
) -> Verdict<()> {
    let Some(first) = samples.iter().rposition(|s| s.done <= from) else {
        return Verdict::Failed(format!(
            "receiver {i}: no reading at or before the start of the checked interval"
        ));
    };
    let Some(last) = samples.iter().position(|s| s.at >= to) else {
        return Verdict::Pending;
    };
    let mut prev: Option<&Sample> = None;
    for s in &samples[first..=last] {
        if let Some(p) = prev
            && unobserved(p, s) > MAX_GAP
        {
            return Verdict::Failed(format!(
                "receiver {i}: unobserved from +{:.2} s to +{:.2} s",
                offset(p, from),
                secs(s.done.saturating_duration_since(from))
            ));
        }
        prev = Some(s);
        if s.state == "?" {
            return Verdict::Failed(format!(
                "receiver {i}: reading failed at +{:.2} s",
                offset(s, from)
            ));
        }
        if !s.established() || s.since != since {
            return Verdict::Failed(format!(
                "receiver {i}: session disturbed ({} since {})",
                s.state, s.since
            ));
        }
        if s.imported != count {
            return Verdict::Failed(format!(
                "receiver {i}: held {} routes, expected {count}",
                s.imported
            ));
        }
        if s.withdraws_received != withdraws {
            return Verdict::Failed(format!(
                "receiver {i}: received {} withdrawals",
                s.withdraws_received.saturating_sub(withdraws)
            ));
        }
    }
    Verdict::Done(())
}

/// Takes a baseline of every receiver from a reading launched after this call,
/// before the caller acts. A failed reading is an observer failure, not a
/// baseline.
async fn take_baselines(mon: &Monitor) -> Res<Vec<Baseline>> {
    let t = Instant::now();
    let mut out = Vec::new();
    for i in 0..mon.samples.len() {
        loop {
            let s = mon.samples[i]
                .lock()
                .expect("lock")
                .iter()
                .find(|s| s.at >= t)
                .cloned();
            match s {
                Some(s) if s.state == "?" => {
                    return Err(format!(
                        "receiver {i}: reading failed while taking a baseline"
                    ));
                }
                Some(s) => {
                    out.push(Baseline::of(&s));
                    break;
                }
                None if t.elapsed() > OBSERVER_GRACE => {
                    return Err(format!(
                        "receiver {i}: no reading within {OBSERVER_GRACE:?} for a baseline"
                    ));
                }
                None => sleep(POLL / 4).await,
            }
        }
    }
    Ok(out)
}

/// Receivers in `which` must stay undisturbed over `[from, to]`; see
/// `judge_undisturbed`. Waits up to `OBSERVER_GRACE` for a reading at or
/// after `to`.
async fn check_undisturbed(
    mon: &Monitor,
    which: &[usize],
    count: u64,
    base: &[Baseline],
    from: Instant,
    to: Instant,
) -> Res<()> {
    let start = Instant::now();
    for &i in which {
        loop {
            let samples = mon.samples[i].lock().expect("lock").clone();
            match judge_undisturbed(
                i,
                &samples,
                count,
                &base[i].since,
                base[i].withdraws,
                from,
                to,
            ) {
                Verdict::Done(()) => break,
                Verdict::Failed(e) => return Err(e),
                Verdict::Pending if start.elapsed() > OBSERVER_GRACE => {
                    return Err(format!(
                        "receiver {i}: no reading within {OBSERVER_GRACE:?} after the checked \
                         interval (observer stalled)"
                    ));
                }
                Verdict::Pending => sleep(POLL).await,
            }
        }
    }
    Ok(())
}

// ── One run ───────────────────────────────────────────────────────────────────

#[allow(clippy::cast_precision_loss)]
fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
async fn one_run(
    args: &Args,
    dut_kind: Dut,
    scale: u32,
    dir: &Path,
    guard: &Guard,
    m: &mut RunMetrics,
    dut_slot: &mut Option<DutHandle>,
) -> Res<()> {
    let deadline = Duration::from_secs(args.timeout_secs);
    let prefixes: Vec<(Ipv4Addr, u8)> = (0..scale).map(base_prefix).collect();
    let n = u64::from(scale);

    // ── 1. Originate ─────────────────────────────────────────────────────────
    // Cleanup owns the daemon from here on, whatever fails next.
    *dut_slot = Some(start_dut(args, dut_kind, dir, "daemon.log").await?);
    let dut = dut_slot.as_mut().expect("just set");
    let pid = dut.pid();
    guard.dut_pid.store(pid, Ordering::Relaxed);
    sleep(Duration::from_secs(1)).await;
    record_mem(m, pid, "baseline");
    let early_mon = if args.sessions_first {
        if dut_kind == Dut::Pathvectord {
            complete_replay().await?;
        }
        let mon = Monitor::start();
        let t0 = Instant::now();
        for i in 0..receivers() {
            start_receiver(args, i, dir).await?;
        }
        wait_receivers(
            &mon,
            guard,
            &all_receivers(),
            0,
            t0,
            deadline,
            None,
            false,
            pid,
        )
        .await
        .map_err(|e| format!("sessions first: {e}"))?;
        Some(mon)
    } else {
        None
    };
    let mut upd0 = Vec::new();
    for i in 0..receivers() {
        upd0.push(updates_sent(dut, i).await.unwrap_or(0));
    }
    let st = Stats::begin(pid);
    let push_res = tokio::time::timeout(deadline, push(dut, &prefixes, false, args.batch)).await;
    let api_time = st.t0.elapsed();
    push_res.map_err(|_| format!("origination exceeded {deadline:?}"))??;
    // GoBGP answers AddPathStream before it has applied the paths, so the
    // time counts until the daemon's own table holds them all.
    let originate_time = wait_table(dut, n, st.t0, deadline, guard).await? - st.t0;
    m.insert("originate.api_secs".into(), secs(api_time));
    m.insert("originate.secs".into(), secs(originate_time));
    m.insert("originate.cpu_secs".into(), st.cpu());
    m.insert(
        "originate.routes_per_sec".into(),
        n as f64 / secs(originate_time),
    );
    sleep(Duration::from_secs(2)).await;
    record_mem(m, pid, "originated");
    if let (Some(rss), Some(base)) = (m.get("originated.rss_mib"), m.get("baseline.rss_mib")) {
        m.insert(
            "originated.bytes_per_route".into(),
            (rss - base) * 1_048_576.0 / n as f64,
        );
    }
    println!(
        "  originate {n}: {:.2} s, RSS {:.0} MiB",
        secs(originate_time),
        m.get("originated.rss_mib").copied().unwrap_or(0.0)
    );

    let mon = if let Some(mon) = early_mon {
        // Routes went out while being originated: time to both receivers full.
        let res = wait_receivers(
            &mon,
            guard,
            &all_receivers(),
            n,
            st.t0,
            deadline,
            None,
            false,
            pid,
        )
        .await;
        let reached = match res {
            Ok(r) => r,
            Err(e) => {
                dump_samples(&mon, dir);
                return Err(format!("live advertise: {e}"));
            }
        };
        let done = reached.iter().filter_map(|x| x.full).max().expect("full");
        m.insert("live_advertise.secs".into(), secs(done - st.t0));
        m.insert("live_advertise.cpu_secs".into(), st.cpu());
        for (i, before) in upd0.iter().enumerate() {
            if let Some(u) = updates_sent(dut, i).await {
                let sent = u.saturating_sub(*before);
                m.insert(format!("live_advertise.r{i}.updates"), sent as f64);
                if sent > 0 {
                    m.insert(
                        format!("live_advertise.r{i}.nlri_per_update"),
                        n as f64 / sent as f64,
                    );
                }
            }
        }
        sleep(Duration::from_secs(2)).await;
        record_mem(m, pid, "advertised");
        if let (Some(rss), Some(base)) = (m.get("advertised.rss_mib"), m.get("baseline.rss_mib")) {
            m.insert(
                "advertised.bytes_per_route".into(),
                (rss - base) * 1_048_576.0 / n as f64,
            );
        }
        println!(
            "  live advertise: every receiver full {:.2} s after origination started",
            secs(done - st.t0)
        );
        mon
    } else {
        if args.phases.is_empty() {
            return Ok(());
        }
        // Release a pathvectord's held sessions. Reading the instance id
        // through `originated_routes` would list the whole table; ask for one
        // page instead.
        if let DutHandle::Pathvectord { .. } = dut {
            complete_replay().await?;
        }
        Monitor::start()
    };

    // ── 2. Advertise to both receivers ──────────────────────────────────────
    let result = async {
        if !args.sessions_first {
            let st = Stats::begin(pid);
            let mut upd0 = Vec::new();
            for i in 0..receivers() {
                upd0.push(updates_sent(dut, i).await.unwrap_or(0));
            }
            let t0 = Instant::now();
            for i in 0..receivers() {
                start_receiver(args, i, dir).await?;
            }
            let reached = wait_receivers(
                &mon,
                guard,
                &all_receivers(),
                n + args.expect_extra,
                t0,
                deadline,
                None,
                false,
                pid,
            )
            .await?;
            let mut worst: f64 = 0.0;
            for (i, r) in reached.iter().enumerate() {
                let est = r.established.expect("full implies established");
                let full = r.full.expect("done");
                let d = secs(full - est);
                worst = worst.max(d);
                m.insert(format!("advertise.r{i}.secs"), d);
                if let Some(u) = updates_sent(dut, i).await {
                    let sent = u.saturating_sub(upd0[i]);
                    m.insert(format!("advertise.r{i}.updates"), sent as f64);
                    if sent > 1 {
                        // One of them is End-of-RIB.
                        m.insert(
                            format!("advertise.r{i}.nlri_per_update"),
                            n as f64 / (sent - 1) as f64,
                        );
                    }
                }
            }
            m.insert("advertise.secs".into(), worst);
            m.insert("advertise.cpu_secs".into(), st.cpu());
            sleep(Duration::from_secs(2)).await;
            record_mem(m, pid, "advertised");
            if let (Some(rss), Some(base)) =
                (m.get("advertised.rss_mib"), m.get("baseline.rss_mib"))
            {
                m.insert(
                    "advertised.bytes_per_route".into(),
                    (rss - base) * 1_048_576.0 / n as f64,
                );
            }
            println!(
                "  advertise to {} receivers: {worst:.2} s after Established",
                receivers()
            );
        }

        // ── 3. Bursts ───────────────────────────────────────────────────────
        if args.phases.contains(&Phase::Burst) && args.burst_scales.contains(&scale) {
            for &k in &args.bursts {
                let extra: Vec<(Ipv4Addr, u8)> = (0..k).map(burst_prefix).collect();
                for rep in 1..=args.burst_reps {
                    // Read before the burst, not found in the wait's window.
                    let base = take_baselines(&mon)
                        .await
                        .map_err(|e| format!("burst {k}: {e}"))?;
                    for (withdraw, target, label) in
                        [(false, n + u64::from(k), "announce"), (true, n, "withdraw")]
                    {
                        let st = Stats::begin(pid);
                        let t0 = Instant::now();
                        tokio::time::timeout(deadline, push(dut, &extra, withdraw, args.batch))
                            .await
                            .map_err(|_| {
                                format!("burst {k} {label}: API exceeded {deadline:?}")
                            })??;
                        let api = t0.elapsed();
                        let r = wait_receivers(
                            &mon,
                            guard,
                            &all_receivers(),
                            target,
                            t0,
                            deadline,
                            None,
                            false,
                            pid,
                        )
                        .await
                        .map_err(|e| format!("burst {k} {label}: {e}"))?;
                        let done = r.iter().filter_map(|x| x.full).max().expect("full");
                        let key = format!("burst{k}.{label}");
                        m.insert(format!("{key}.rep{rep}.secs"), secs(done - t0));
                        m.insert(format!("{key}.rep{rep}.api_secs"), secs(api));
                        m.insert(format!("{key}.rep{rep}.cpu_secs"), st.cpu());
                        // The sessions must not have been reset by the burst.
                        // The sessions must not have been reset by the burst:
                        // "since" changes with every state change, so a
                        // reading after the wait with the baseline's "since"
                        // shows the session held throughout.
                        let after = take_baselines(&mon)
                            .await
                            .map_err(|e| format!("burst {k} {label}: {e}"))?;
                        for (i, (b, a)) in base.iter().zip(&after).enumerate() {
                            if a.since != b.since {
                                return Err(format!(
                                    "burst {k} {label}: receiver {i} session reset"
                                ));
                            }
                        }
                        println!(
                            "  burst {k} {label} #{rep}: API {:.2} s, every receiver {:.2} s",
                            secs(api),
                            secs(done - t0)
                        );
                    }
                }
            }
        }

        // ── 4. Reset receiver 0 ─────────────────────────────────────────────
        if args.phases.contains(&Phase::Reset) {
            // Read before the restart, not found in the wait's window.
            let base = take_baselines(&mon)
                .await
                .map_err(|e| format!("reset: {e}"))?;
            let st = Stats::begin(pid);
            let u0 = updates_sent(dut, 0).await.unwrap_or(0);
            let t0 = Instant::now();
            run_cmd(
                docker(&["exec", &receiver_container(0), "birdc", "restart", "dut"]),
                Duration::from_secs(30),
            )
            .await?;
            let r = wait_receivers(&mon, guard, &[0], n, t0, deadline, Some(&base), false, pid)
                .await
                .map_err(|e| format!("reset: {e}"))?;
            let est = r[0].established.expect("est");
            let full = r[0].full.expect("full");
            let full_done = r[0].full_done.expect("full");
            m.insert("reset.secs".into(), secs(full - est));
            m.insert("reset.cpu_secs".into(), st.cpu());
            // Both counters are cumulative across the session reset (a
            // process-lifetime Prometheus counter; GoBGP's peer counter, whose
            // recorded deltas are the resend, not ~0), so the difference is
            // what was sent to the new session.
            if let Some(u) = updates_sent(dut, 0).await {
                m.insert("reset.updates".into(), u.saturating_sub(u0) as f64);
            }
            check_undisturbed(&mon, &all_receivers()[1..], n, &base, t0, full_done)
                .await
                .map_err(|e| format!("reset: other peer: {e}"))?;
            println!(
                "  reset receiver 0: re-advertised in {:.2} s{}",
                secs(full - est),
                if receivers() > 1 {
                    "; receiver 1 undisturbed"
                } else {
                    ""
                }
            );
        }

        // ── 5. Replay after restart (pathvectord) ───────────────────────────
        if args.phases.contains(&Phase::Replay)
            && args.replay_scales.contains(&scale)
            && dut_kind == Dut::Pathvectord
        {
            // Read before the restart, not found in the wait's window.
            let base = take_baselines(&mon)
                .await
                .map_err(|e| format!("replay: {e}"))?;
            let t_kill = Instant::now();
            // SIGTERM, as a service manager would stop it.
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
            Ok::<_, String>(Some((t_kill, base)))
        } else {
            Ok(None)
        }
    }
    .await;

    let replay_from = match result {
        Ok(v) => v,
        Err(e) => {
            dump_samples(&mon, dir);
            mon.stop().await;
            return Err(e);
        }
    };

    let res = match replay_from {
        Some((t_kill, base)) => {
            replay(
                args, dir, guard, m, dut_slot, &mon, n, &prefixes, t_kill, &base,
            )
            .await
        }
        None => Ok(()),
    };
    dump_samples(&mon, dir);
    mon.stop().await;
    res
}

/// Writes every receiver reading, relative to the first, for the record.
fn dump_samples(mon: &Monitor, dir: &Path) {
    for i in 0..receivers() {
        let samples = mon.samples[i].lock().expect("lock").clone();
        let Some(t0) = samples.first().map(|s| s.at) else {
            continue;
        };
        let mut out =
            String::from("secs\tstate\tsince\timported\twithdraws_received\tupdates_received\n");
        for s in samples {
            let _ = writeln!(
                out,
                "{:.3}\t{}\t{}\t{}\t{}\t{}",
                secs(s.at - t0),
                s.state,
                s.since,
                s.imported,
                s.withdraws_received,
                s.updates_received
            );
        }
        let _ = std::fs::write(dir.join(format!("receiver-r{i}.tsv")), out);
    }
}

/// Reads the daemon instance id with a one-route page and calls `CompleteReplay`.
async fn complete_replay() -> Res<()> {
    tokio::time::timeout(Duration::from_secs(30), complete_replay_unbounded())
        .await
        .map_err(|_| "CompleteReplay: no answer within 30 s".to_string())?
}

async fn complete_replay_unbounded() -> Res<()> {
    let endpoint = format!("http://127.0.0.1:{PV_GRPC_PORT}");
    let ch = Channel::from_shared(endpoint)
        .map_err(|e| e.to_string())?
        .connect()
        .await
        .map_err(|e| e.to_string())?;
    let mut orig = pv_proto::origination_service_client::OriginationServiceClient::new(ch.clone())
        .max_decoding_message_size(16 << 20);
    let page = orig
        .list_originated_routes(pv_proto::ListOriginatedRoutesRequest {
            page_size: 1,
            page_token: String::new(),
        })
        .await
        .map_err(|e| format!("ListOriginatedRoutes: {e}"))?
        .into_inner();
    let mut peers = pv_proto::peer_service_client::PeerServiceClient::new(ch);
    let outcome = peers
        .complete_replay(pv_proto::CompleteReplayRequest {
            daemon_instance_id: page.daemon_instance_id,
        })
        .await
        .map_err(|e| format!("CompleteReplay: {e}"))?
        .into_inner();
    println!("  CompleteReplay: outcome {}", outcome.outcome);
    Ok(())
}

#[allow(
    clippy::all,
    clippy::pedantic,
    dead_code,
    unused_imports,
    non_camel_case_types
)]
mod pv_proto {
    include!(concat!(env!("OUT_DIR"), "/pathvector.v1.rs"));
}

#[allow(clippy::too_many_arguments, clippy::cast_precision_loss)]
async fn replay(
    args: &Args,
    dir: &Path,
    guard: &Guard,
    m: &mut RunMetrics,
    dut_slot: &mut Option<DutHandle>,
    mon: &Monitor,
    n: u64,
    prefixes: &[(Ipv4Addr, u8)],
    t_kill: Instant,
    old: &[Baseline],
) -> Res<()> {
    let deadline = Duration::from_secs(args.timeout_secs);
    // Reap the old process.
    if let Some(DutHandle::Pathvectord { mut child, .. }) = dut_slot.take() {
        let waited = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(Some(_)) = child.0.try_wait() {
                    return;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        if waited.is_err() {
            m.insert("replay.sigterm_ignored".into(), 1.0);
        }
        // Dropping `child` kills it if SIGTERM was ignored, and reaps it.
        drop(child);
    }
    let stopped = t_kill.elapsed();
    let t_start = Instant::now();
    *dut_slot = Some(start_dut(args, Dut::Pathvectord, dir, "daemon-replay.log").await?);
    let dut = dut_slot.as_mut().expect("just set");
    let pid = dut.pid();
    guard.dut_pid.store(pid, Ordering::Relaxed);
    let st = Stats::begin(pid);
    let push_res = tokio::time::timeout(deadline, push(dut, prefixes, false, args.batch)).await;
    push_res.map_err(|_| "replay: origination exceeded the deadline".to_string())??;
    let pushed = wait_table(dut, n, t_start, deadline, guard).await? - t_start;
    complete_replay().await?;
    let released = t_start.elapsed();
    let r = wait_receivers(
        mon,
        guard,
        &all_receivers(),
        n,
        t_start,
        deadline,
        Some(old),
        true,
        pid,
    )
    .await
    .map_err(|e| format!("replay: {e}"))?;
    let done = r.iter().filter_map(|x| x.full).max().expect("full");
    m.insert("replay.stop_secs".into(), secs(stopped));
    m.insert("replay.originate_secs".into(), secs(pushed));
    m.insert("replay.released_secs".into(), secs(released));
    m.insert("replay.secs".into(), secs(done - t_start));
    m.insert("replay.cpu_secs".into(), st.cpu());
    for i in 0..receivers() {
        let samples = mon.since(i, t_kill);
        let min = samples
            .iter()
            .filter(|s| s.state != "?" && s.at <= done)
            .map(|s| s.imported)
            .min()
            .unwrap_or(0);
        m.insert(format!("replay.r{i}.min_count"), min as f64);
        // How long the receiver held fewer than all routes.
        let short: Vec<&Sample> = samples
            .iter()
            .filter(|s| s.state != "?" && s.at <= done && s.imported < n)
            .collect();
        if let (Some(a), Some(b)) = (short.first(), short.last()) {
            m.insert(format!("replay.r{i}.short_secs"), secs(b.at - a.at));
        }
    }
    record_mem(m, pid, "replayed");
    println!(
        "  replay: stop {:.2} s, originate {:.2} s, released {:.2} s, both full {:.2} s after start; \
         min counts {} / {}",
        secs(stopped),
        secs(pushed),
        secs(released),
        secs(done - t_start),
        m.get("replay.r0.min_count").copied().unwrap_or(-1.0),
        m.get("replay.r1.min_count").copied().unwrap_or(-1.0),
    );
    Ok(())
}

// ── Main ──────────────────────────────────────────────────────────────────────

async fn cleanup_all(dir: &Path, dut: Option<DutHandle>) {
    for i in 0..MAX_RECEIVERS {
        let name = receiver_container(i);
        if let Ok(out) = run_cmd(docker(&["logs", &name]), Duration::from_secs(30)).await {
            let _ = std::fs::write(dir.join(format!("bird-r{i}.log")), out);
        }
        // `docker logs` prints the daemon's stderr on our stderr; also keep it.
        if let Ok(o) = Command::new("docker")
            .args(["logs", &name])
            .kill_on_drop(true)
            .output()
            .await
        {
            let _ = std::fs::write(dir.join(format!("bird-r{i}.log")), o.stderr);
        }
        if let Err(e) = remove_container(&name).await {
            eprintln!("{e}");
        }
    }
    stop_dut(dut, dir).await;
}

/// The run's result once every phase has returned: failures latched while
/// it ran (the memory guard, which kills the daemon; the daemon exiting) fail
/// it even if no later wait noticed them, whichever path the run took.
fn run_verdict(res: Res<()>, guard_tripped: bool, daemon_exited: bool) -> Res<()> {
    let latched = if guard_tripped {
        Some("memory guard tripped: MemAvailable fell below the limit")
    } else if daemon_exited {
        Some("the daemon under test exited before the run ended")
    } else {
        None
    };
    match (res, latched) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(l)) => Err(l.to_string()),
        (Err(e), Some(l)) => Err(format!("{l}; {e}")),
        (Err(e), None) => Err(e),
    }
}

fn cpu_power_settings() -> String {
    let read = |f: &str| {
        std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu0/cpufreq/{f}"))
            .map_or_else(|_| "unknown".into(), |s| s.trim().to_string())
    };
    format!(
        "governor {}, EPP {}",
        read("scaling_governor"),
        read("energy_performance_preference")
    )
}

/// What a later run needs to be comparable with this one: the source commit
/// and the host. Deliberately omits the host name and any user or path.
fn run_context(args: &Args) -> String {
    let cmd = |prog: &str, argv: &[&str]| {
        std::process::Command::new(prog)
            .args(argv)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let file = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let field = |text: &str, key: &str| {
        text.lines().find_map(|l| l.strip_prefix(key)).map(|v| {
            v.trim_start_matches([' ', '\t', ':', '='])
                .trim()
                .trim_matches('"')
                .to_string()
        })
    };
    let unknown = || "not recorded".to_string();
    let commit = cmd("git", &["rev-parse", "HEAD"]).map_or_else(unknown, |sha| {
        let dirty = cmd("git", &["status", "--porcelain", "--untracked-files=no"]).is_some();
        if dirty {
            format!("{sha} (with uncommitted changes)")
        } else {
            sha
        }
    });
    let cpu = field(&file("/proc/cpuinfo"), "model name").unwrap_or_else(unknown);
    let threads =
        std::thread::available_parallelism().map_or_else(|_| unknown(), |n| n.to_string());
    let mem = field(&file("/proc/meminfo"), "MemTotal")
        .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok())
        .map_or_else(unknown, |kib| format!("{:.1} GiB", kib / 1_048_576.0));
    let kernel = Some(file("/proc/sys/kernel/osrelease").trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(unknown);
    let os = field(&file("/etc/os-release"), "PRETTY_NAME").unwrap_or_else(unknown);
    let docker =
        cmd("docker", &["version", "--format", "{{.Server.Version}}"]).unwrap_or_else(unknown);
    format!(
        "Run context: commit {commit}; CPU {cpu}, {threads} threads; RAM {mem}; \
         kernel {kernel}; OS {os}; Docker {docker}; GoBGP image {}; BIRD image {}.",
        args.gobgp_image, args.bird_image,
    )
}

fn median_range(v: &mut [f64]) -> (f64, f64, f64) {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let med = if n % 2 == 1 {
        v[n / 2]
    } else {
        f64::midpoint(v[n / 2 - 1], v[n / 2])
    };
    (med, v[0], v[n - 1])
}

fn render(outcomes: &[RunOutcome], args: &Args, power: &str, context: &str) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# capacity results\n");
    let _ = writeln!(s, "{context}\n");
    let _ = writeln!(
        s,
        "CPU: {power}. Receivers: {} x BIRD ({}), extended messages {}. Batch {}. Sessions first: {}.\n",
        args.receivers,
        args.bird_image,
        if args.extended_messages { "on" } else { "off" },
        args.batch,
        args.sessions_first
    );
    let _ = writeln!(s, "## Failures\n");
    let mut any = false;
    for o in outcomes {
        if let Some(e) = &o.error {
            any = true;
            let _ = writeln!(s, "- {} {} run {}: {e}", o.dut.name(), o.scale, o.run);
        }
    }
    if !any {
        let _ = writeln!(s, "none");
    }
    let _ = writeln!(
        s,
        "\n## Metrics (median [min–max] over runs that reached them)\n"
    );
    let mut keys: BTreeMap<(String, u32, String), Vec<f64>> = BTreeMap::new();
    for o in outcomes {
        for (k, v) in &o.metrics {
            keys.entry((o.dut.name().to_string(), o.scale, k.clone()))
                .or_default()
                .push(*v);
        }
    }
    let _ = writeln!(
        s,
        "| daemon | scale | metric | median | range | n |\n|---|---|---|---|---|---|"
    );
    for ((d, sc, k), mut v) in keys {
        let (med, lo, hi) = median_range(&mut v);
        let _ = writeln!(
            s,
            "| {d} | {sc} | {k} | {med:.2} | {lo:.2}–{hi:.2} | {} |",
            v.len()
        );
    }
    let _ = writeln!(s, "\n## Raw\n\n```");
    for o in outcomes {
        for (k, v) in &o.metrics {
            let _ = writeln!(s, "{}\t{}\t{}\t{k}\t{v:.4}", o.dut.name(), o.scale, o.run);
        }
    }
    let _ = writeln!(s, "```");
    s
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args = Args::parse();
    RECEIVER_COUNT.store(usize::from(args.receivers), Ordering::Relaxed);
    let power = cpu_power_settings();
    println!("CPU power: {power}");
    let context = run_context(&args);
    println!("{context}");
    std::fs::create_dir_all(&args.work_dir).expect("work dir");
    let guard = Guard::start(args.min_available_gib);
    // Leftovers from an aborted run would hold the ports.
    for i in 0..MAX_RECEIVERS {
        let _ = remove_container(&receiver_container(i)).await;
    }
    let _ = remove_container(GOBGP_CONTAINER).await;

    let mut outcomes = Vec::new();
    let mut first = true;
    for &scale in &args.scales {
        for &dut in &args.daemons {
            for run in 1..=args.runs {
                if !first {
                    sleep(Duration::from_secs(args.pause_secs)).await;
                }
                first = false;
                let dir = args
                    .work_dir
                    .join(format!("{}-{scale}-run{run}", dut.name()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).expect("run dir");
                println!("━━ {} {scale} run {run}", dut.name());
                guard.tripped.store(false, Ordering::Relaxed);
                guard.min_avail_kib.store(u32::MAX, Ordering::Relaxed);
                let mut metrics = RunMetrics::new();
                let mut slot = None;
                let res = one_run(&args, dut, scale, &dir, &guard, &mut metrics, &mut slot).await;
                // Peak of the last daemon process, before it is stopped.
                if let Some(d) = &slot {
                    record_mem(&mut metrics, d.pid(), "final");
                }
                metrics.insert(
                    "host.min_available_gib".into(),
                    f64::from(guard.min_avail_kib.load(Ordering::Relaxed)) / 1_048_576.0,
                );
                // Disarm the guard, then take the run's final verdict on every
                // path: no trip can land after it is read.
                guard.dut_pid.store(0, Ordering::Relaxed);
                let exited = slot.as_mut().is_some_and(DutHandle::exited);
                let res = run_verdict(res, guard.tripped.load(Ordering::Relaxed), exited);
                cleanup_all(&dir, slot).await;
                if let Err(e) = &res {
                    println!("  FAILED: {e}");
                }
                outcomes.push(RunOutcome {
                    dut,
                    scale,
                    run,
                    metrics,
                    error: res.err(),
                });
                let report = render(&outcomes, &args, &power, &context);
                let _ = std::fs::write(args.work_dir.join("results.md"), &report);
            }
        }
    }
    let report = render(&outcomes, &args, &power, &context);
    println!("\n{report}");
    if outcomes.iter().any(|o| o.error.is_some()) {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    //! Fixed-time histories for the receiver verdicts. Each expected outcome
    //! follows from what the readings show, not from the implementation: a
    //! wait passes only if every receiver was seen holding the target on one
    //! session, all of them together, by the deadline; an isolation check
    //! passes only if the other receiver was seen throughout and unchanged.

    use super::*;

    const N: u64 = 1000;
    /// How long each fixed reading's `docker exec` took.
    const EXEC_MS: u64 = 20;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    fn up(t0: Instant, ms: u64, since: &str, imported: u64) -> Sample {
        Sample {
            at: at(t0, ms),
            done: at(t0, ms + EXEC_MS),
            state: "Established".into(),
            since: since.into(),
            imported,
            withdraws_received: 0,
            updates_received: imported,
        }
    }

    fn down(t0: Instant, ms: u64, state: &str) -> Sample {
        Sample {
            at: at(t0, ms),
            done: at(t0, ms + EXEC_MS),
            state: state.into(),
            since: "t9".into(),
            imported: 0,
            withdraws_received: 0,
            updates_received: 0,
        }
    }

    fn unread(t0: Instant, ms: u64) -> Sample {
        Sample {
            at: at(t0, ms),
            done: at(t0, ms + EXEC_MS),
            state: "?".into(),
            since: String::new(),
            imported: 0,
            withdraws_received: 0,
            updates_received: 0,
        }
    }

    /// Readings every 200 ms over `[from_ms, to_ms]`, each made by `f`.
    fn every(from_ms: u64, to_ms: u64, mut f: impl FnMut(u64) -> Sample) -> Vec<Sample> {
        (from_ms..=to_ms).step_by(200).map(&mut f).collect()
    }

    fn spec(t0: Instant, deadline_ms: u64) -> WaitSpec<'static> {
        WaitSpec {
            target: N,
            from: t0,
            deadline: Duration::from_millis(deadline_ms),
            old: None,
            allow_drop: false,
        }
    }

    fn failed<T: std::fmt::Debug>(v: &Verdict<T>) -> bool {
        matches!(v, Verdict::Failed(_))
    }

    // ── judge_wait ──────────────────────────────────────────────────────────

    #[test]
    fn wait_passes_when_both_hold_together() {
        let t0 = Instant::now();
        // r0 Established at 0.2 s, full from 1.0 s; r1 full from 3.0 s.
        let r0 = every(200, 3400, |ms| {
            up(t0, ms, "t1", if ms < 1000 { 0 } else { N })
        });
        let r1 = every(200, 3400, |ms| {
            up(t0, ms, "t2", if ms < 3000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0), (1, r1)], &spec(t0, 5000));
        let Verdict::Done(r) = v else {
            panic!("expected Done, got {v:?}")
        };
        assert_eq!(r[0].established, Some(at(t0, 200)));
        assert_eq!(r[0].full, Some(at(t0, 1000)));
        assert_eq!(r[1].full, Some(at(t0, 3000)));
    }

    #[test]
    fn wait_fails_when_a_full_receiver_drops_while_the_other_converges() {
        let t0 = Instant::now();
        // r0 full at 1.0 s, Idle with 0 at 2.0 s, back (new session) at
        // 2.4 s; r1 full only at 3.0 s. They never held N together on the
        // sessions they started with.
        let mut r0 = every(200, 1800, |ms| {
            up(t0, ms, "t1", if ms < 1000 { 0 } else { N })
        });
        r0.push(down(t0, 2000, "Idle"));
        r0.push(down(t0, 2200, "Active"));
        r0.extend(every(2400, 3400, |ms| up(t0, ms, "t3", N)));
        let r1 = every(200, 3400, |ms| {
            up(t0, ms, "t2", if ms < 3000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0), (1, r1)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_fails_when_a_full_receiver_loses_routes_before_the_other_is_full() {
        let t0 = Instant::now();
        let r0 = every(200, 3400, |ms| {
            up(
                t0,
                ms,
                "t1",
                if (1000..2000).contains(&ms) { N } else { N - 1 },
            )
        });
        let r1 = every(200, 3400, |ms| {
            up(t0, ms, "t2", if ms < 3000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0), (1, r1)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_rejects_a_first_full_reading_taken_after_the_deadline() {
        let t0 = Instant::now();
        // Deadline 5 s; first full reading at 9 s, inspected at once.
        let r0 = every(200, 9000, |ms| {
            up(t0, ms, "t1", if ms < 9000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_accepts_an_on_time_full_reading_inspected_late() {
        let t0 = Instant::now();
        // Full from 4 s; the readings run on to 9 s before being judged.
        let r0 = every(200, 9000, |ms| {
            up(t0, ms, "t1", if ms < 4000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0)], &spec(t0, 5000));
        let Verdict::Done(r) = v else {
            panic!("expected Done, got {v:?}")
        };
        assert_eq!(r[0].full, Some(at(t0, 4000)));
    }

    #[test]
    fn wait_fails_when_readings_pass_the_deadline_without_a_full_one() {
        let t0 = Instant::now();
        let r0 = every(200, 5200, |ms| up(t0, ms, "t1", N - 1));
        let v = judge_wait(&[(0, r0)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_is_pending_before_the_deadline_without_a_full_reading() {
        let t0 = Instant::now();
        let r0 = every(200, 3000, |ms| up(t0, ms, "t1", N - 1));
        assert_eq!(judge_wait(&[(0, r0)], &spec(t0, 5000)), Verdict::Pending);
    }

    #[test]
    fn wait_is_pending_until_an_early_receiver_is_seen_at_the_common_time() {
        let t0 = Instant::now();
        // r0 full at 1 s but its last reading is at 2.8 s; r1 full at 3 s.
        let r0 = every(200, 2800, |ms| {
            up(t0, ms, "t1", if ms < 1000 { 0 } else { N })
        });
        let r1 = every(200, 3000, |ms| {
            up(t0, ms, "t2", if ms < 3000 { 0 } else { N })
        });
        assert_eq!(
            judge_wait(&[(0, r0), (1, r1)], &spec(t0, 5000)),
            Verdict::Pending
        );
    }

    #[test]
    fn wait_fails_on_a_failed_reading_after_a_receiver_is_full() {
        let t0 = Instant::now();
        let mut r0 = every(200, 1800, |ms| {
            up(t0, ms, "t1", if ms < 1000 { 0 } else { N })
        });
        r0.push(unread(t0, 2000));
        r0.extend(every(2200, 3400, |ms| up(t0, ms, "t1", N)));
        let r1 = every(200, 3400, |ms| {
            up(t0, ms, "t2", if ms < 3000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0), (1, r1)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_fails_on_a_gap_in_readings_after_a_receiver_is_full() {
        let t0 = Instant::now();
        let mut r0 = every(200, 1000, |ms| {
            up(t0, ms, "t1", if ms < 1000 { 0 } else { N })
        });
        r0.extend(every(2600, 3400, |ms| up(t0, ms, "t1", N)));
        let r1 = every(200, 3400, |ms| {
            up(t0, ms, "t2", if ms < 3000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0), (1, r1)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_fails_on_a_session_replaced_between_readings_before_full() {
        let t0 = Instant::now();
        // The "since" changes while Established: the session dropped and came
        // back between two readings.
        let r0 = every(200, 2000, |ms| {
            up(
                t0,
                ms,
                if ms < 1000 { "t1" } else { "t3" },
                if ms < 1600 { 0 } else { N },
            )
        });
        let v = judge_wait(&[(0, r0)], &spec(t0, 5000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn wait_skips_failed_readings_while_a_receiver_starts() {
        let t0 = Instant::now();
        let mut r0 = vec![unread(t0, 0), unread(t0, 200), down(t0, 400, "Active")];
        r0.extend(every(600, 1400, |ms| {
            up(t0, ms, "t1", if ms < 1000 { 0 } else { N })
        }));
        assert!(matches!(
            judge_wait(&[(0, r0)], &spec(t0, 5000)),
            Verdict::Done(_)
        ));
    }

    #[test]
    fn wait_with_old_since_counts_only_the_new_session_resending() {
        let t0 = Instant::now();
        let old = vec![Baseline {
            since: "t1".into(),
            updates: N,
            withdraws: 0,
        }];
        let s = WaitSpec {
            old: Some(&old),
            allow_drop: true,
            ..spec(t0, 5000)
        };
        // Retained N on the old session, then a new session that has
        // received only half the announcements but still shows N (stale).
        let mut r0 = every(0, 400, |ms| up(t0, ms, "t1", N));
        let mut gone = down(t0, 600, "Active");
        (gone.imported, gone.updates_received) = (N, N);
        r0.push(gone);
        r0.extend(every(800, 1600, |ms| {
            let mut x = up(t0, ms, "t2", N);
            x.updates_received = N + N / 2;
            x
        }));
        assert_eq!(judge_wait(&[(0, r0.clone())], &s), Verdict::Pending);
        // Once the new session has resent N, it is full.
        r0.extend(every(1800, 2000, |ms| {
            let mut x = up(t0, ms, "t2", N);
            x.updates_received = 2 * N;
            x
        }));
        let Verdict::Done(r) = judge_wait(&[(0, r0)], &s) else {
            panic!("expected Done")
        };
        assert_eq!(r[0].full, Some(at(t0, 1800)));
    }

    // ── judge_undisturbed ───────────────────────────────────────────────────

    fn undisturbed(samples: &[Sample], t0: Instant) -> Verdict<()> {
        judge_undisturbed(1, samples, N, "t2", 0, at(t0, 1000), at(t0, 3000))
    }

    #[test]
    fn isolation_passes_when_observed_throughout() {
        let t0 = Instant::now();
        let r1 = every(0, 3400, |ms| up(t0, ms, "t2", N));
        assert_eq!(undisturbed(&r1, t0), Verdict::Done(()));
    }

    #[test]
    fn isolation_fails_when_every_reading_failed() {
        let t0 = Instant::now();
        let r1 = every(0, 3400, |ms| unread(t0, ms));
        assert!(failed(&undisturbed(&r1, t0)));
    }

    #[test]
    fn isolation_fails_with_no_readings() {
        let t0 = Instant::now();
        assert!(failed(&undisturbed(&[], t0)));
    }

    #[test]
    fn isolation_fails_with_no_reading_inside_the_interval() {
        let t0 = Instant::now();
        // One reading before the interval and one well after it.
        let r1 = vec![up(t0, 800, "t2", N), up(t0, 5000, "t2", N)];
        assert!(failed(&undisturbed(&r1, t0)));
    }

    #[test]
    fn isolation_fails_on_a_gap_in_coverage() {
        let t0 = Instant::now();
        let mut r1 = every(0, 1400, |ms| up(t0, ms, "t2", N));
        r1.extend(every(2600, 3400, |ms| up(t0, ms, "t2", N)));
        assert!(failed(&undisturbed(&r1, t0)));
    }

    #[test]
    fn isolation_fails_on_one_failed_reading() {
        let t0 = Instant::now();
        let mut r1 = every(0, 1800, |ms| up(t0, ms, "t2", N));
        r1.push(unread(t0, 2000));
        r1.extend(every(2200, 3400, |ms| up(t0, ms, "t2", N)));
        assert!(failed(&undisturbed(&r1, t0)));
    }

    #[test]
    fn isolation_is_pending_until_a_reading_reaches_the_end() {
        let t0 = Instant::now();
        let r1 = every(0, 2800, |ms| up(t0, ms, "t2", N));
        assert_eq!(undisturbed(&r1, t0), Verdict::Pending);
    }

    #[test]
    fn isolation_fails_on_a_reset_a_lost_route_or_a_withdrawal() {
        let t0 = Instant::now();
        let reset = every(0, 3400, |ms| {
            up(t0, ms, if ms < 2000 { "t2" } else { "t4" }, N)
        });
        assert!(failed(&undisturbed(&reset, t0)));
        let lost = every(0, 3400, |ms| {
            up(t0, ms, "t2", if ms == 2000 { N - 1 } else { N })
        });
        assert!(failed(&undisturbed(&lost, t0)));
        let withdrawn = every(0, 3400, |ms| {
            let mut s = up(t0, ms, "t2", N);
            s.withdraws_received = u64::from(ms >= 2000);
            s
        });
        assert!(failed(&undisturbed(&withdrawn, t0)));
    }

    // ── The real polling path, with an injected observer ────────────────────

    /// BIRD's answer for an Established session holding `routes`.
    fn bird_full(routes: u64) -> String {
        format!(
            "dut        BGP        ---        up     12:00:00.000  Established\n\
             \x20 BGP state:          Established\n\
             \x20   Routes:         {routes} imported, 0 exported, 0 preferred\n\
             \x20   Import updates:          {routes}          0          0          0 \
             {routes}\n\
             \x20   Import withdraws:           0          0        ---          0          0\n"
        )
    }

    /// An observer whose every read takes `delay`, then shows a full table.
    fn slow_full_observer(delay: Duration) -> Observer {
        Arc::new(move |_| {
            Box::pin(async move {
                sleep(delay).await;
                bird_full(N)
            })
        })
    }

    #[tokio::test]
    async fn a_read_launched_before_the_deadline_that_returns_after_it_fails() {
        // The first read starts at once but sees the table only after 300 ms;
        // the deadline is 100 ms. Nothing shows the table was full in time.
        let from = Instant::now();
        let mon = Monitor::start_with(1, &slow_full_observer(Duration::from_millis(300)));
        let spec = WaitSpec {
            deadline: Duration::from_millis(100),
            ..spec(from, 0)
        };
        let r = wait_judged(&mon, &[0], &spec, || Ok(())).await;
        mon.stop().await;
        assert!(r.is_err(), "{r:?}");
    }

    #[tokio::test]
    async fn a_read_that_returns_before_the_deadline_passes() {
        let from = Instant::now();
        let mon = Monitor::start_with(1, &slow_full_observer(Duration::from_millis(10)));
        let spec = WaitSpec {
            deadline: Duration::from_secs(2),
            ..spec(from, 0)
        };
        let r = wait_judged(&mon, &[0], &spec, || Ok(())).await;
        mon.stop().await;
        let r = r.expect("full in time");
        assert!(r[0].full_done.expect("full") <= from + Duration::from_secs(2));
    }

    // ── Daemon ownership ────────────────────────────────────────────────────

    fn running(pid: u32) -> bool {
        // A reaped process has no /proc entry; an unreaped zombie still does.
        Path::new(&format!("/proc/{pid}")).exists()
    }

    /// Spawns a stand-in daemon into `slot`, then fails, as a setup step
    /// after `start_dut` would.
    fn spawn_then_fail(slot: &mut Option<ChildGuard>) -> Res<u32> {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        *slot = Some(ChildGuard(child));
        Err(format!("injected setup error after spawning {pid}"))
    }

    #[test]
    fn a_daemon_is_killed_and_reaped_when_setup_fails() {
        let mut slot = None;
        let err = spawn_then_fail(&mut slot).expect_err("injected");
        let pid = slot.as_ref().map(|c| c.0.id()).expect("owned");
        assert!(running(pid), "{err}");
        drop(slot);
        assert!(
            !running(pid),
            "pid {pid} still has a /proc entry after drop"
        );
    }

    // ── Observation latency in coverage ─────────────────────────────────────

    /// A reading launched at `at_ms` that returned at `done_ms`.
    fn timed(t0: Instant, at_ms: u64, done_ms: u64, since: &str, imported: u64) -> Sample {
        Sample {
            done: at(t0, done_ms),
            ..up(t0, at_ms, since, imported)
        }
    }

    #[test]
    fn isolation_fails_when_one_slow_reading_spans_the_interval() {
        // Codex's example: (0, 20), (200, 9200), (9201, 9221) ms around an
        // interval of 100–9000 ms. The middle reading saw the receiver at
        // some unknown moment in 200–9200 ms; nothing bounds the rest.
        let t0 = Instant::now();
        let r1 = vec![
            timed(t0, 0, 20, "t2", N),
            timed(t0, 200, 9200, "t2", N),
            timed(t0, 9201, 9221, "t2", N),
        ];
        let v = judge_undisturbed(1, &r1, N, "t2", 0, at(t0, 100), at(t0, 9000));
        assert!(failed(&v), "{v:?}");
    }

    #[test]
    fn isolation_passes_with_slow_but_frequent_readings() {
        // Each read takes 300 ms and they start 400 ms apart: no more than
        // 700 ms can pass between two observations.
        let t0 = Instant::now();
        let r1: Vec<Sample> = (0..=25)
            .map(|k| timed(t0, k * 400, k * 400 + 300, "t2", N))
            .collect();
        let v = judge_undisturbed(1, &r1, N, "t2", 0, at(t0, 1000), at(t0, 9000));
        assert_eq!(v, Verdict::Done(()));
    }

    #[test]
    fn wait_fails_when_one_slow_reading_spans_a_full_receiver_s_hold() {
        // r0 is full at 1.0 s; its next reading starts at 1.2 s but returns
        // only at 9.2 s, so it cannot show r0 held N until r1 was full at 9 s.
        let t0 = Instant::now();
        let mut r0 = every(200, 800, |ms| up(t0, ms, "t1", 0));
        r0.push(timed(t0, 1000, 1020, "t1", N));
        r0.push(timed(t0, 1200, 9200, "t1", N));
        r0.push(timed(t0, 9201, 9221, "t1", N));
        let r1 = every(200, 9400, |ms| {
            up(t0, ms, "t2", if ms < 9000 { 0 } else { N })
        });
        let v = judge_wait(&[(0, r0), (1, r1)], &spec(t0, 20_000));
        assert!(failed(&v), "{v:?}");
    }

    // ── The daemon's own table, through the real wait ───────────────────────

    #[tokio::test]
    async fn a_table_count_that_arrives_after_the_deadline_fails() {
        // The query sees N, but only after 300 ms; the deadline is 100 ms.
        let from = Instant::now();
        let r = wait_count(
            async || {
                sleep(Duration::from_millis(300)).await;
                Ok(N)
            },
            N,
            from,
            Duration::from_millis(100),
            || Ok(()),
        )
        .await;
        assert!(r.is_err(), "{r:?}");
    }

    #[tokio::test]
    async fn a_table_count_reached_in_time_passes() {
        let from = Instant::now();
        let mut calls = 0;
        let r = wait_count(
            async || {
                calls += 1;
                sleep(Duration::from_millis(10)).await;
                Ok(if calls < 3 { N - 1 } else { N })
            },
            N,
            from,
            Duration::from_secs(2),
            || Ok(()),
        )
        .await;
        let done = r.expect("in time");
        assert!(done <= from + Duration::from_secs(2));
        assert_eq!(calls, 3);
    }

    // ── Resend proof from an explicit baseline ──────────────────────────────

    fn restart_spec(t0: Instant, old: &[Baseline]) -> WaitSpec<'_> {
        WaitSpec {
            old: Some(old),
            allow_drop: true,
            ..spec(t0, 5000)
        }
    }

    fn new_session(t0: Instant, ms: u64, imported: u64, updates: u64) -> Sample {
        Sample {
            updates_received: updates,
            ..up(t0, ms, "t2", imported)
        }
    }

    #[test]
    fn wait_without_an_old_session_reading_needs_the_baseline_to_prove_a_resend() {
        // Codex's case: the first reading in the window already shows the new
        // session with N routes and 1,500 cumulative updates. The old session
        // had received N (the baseline, read before the restart), so only
        // 500 can be new: the N held may be retained stale routes.
        let t0 = Instant::now();
        let old = [Baseline {
            since: "t1".into(),
            updates: N,
            withdraws: 0,
        }];
        let r0 = vec![new_session(t0, 200, N, N + N / 2)];
        assert_eq!(
            judge_wait(&[(0, r0)], &restart_spec(t0, &old)),
            Verdict::Pending
        );
    }

    #[test]
    fn wait_accepts_a_resend_counted_on_from_the_baseline() {
        // Graceful Restart: the counter kept counting, N + N.
        let t0 = Instant::now();
        let old = [Baseline {
            since: "t1".into(),
            updates: N,
            withdraws: 0,
        }];
        let r0 = vec![new_session(t0, 200, N, 2 * N)];
        assert!(matches!(
            judge_wait(&[(0, r0)], &restart_spec(t0, &old)),
            Verdict::Done(_)
        ));
    }

    #[test]
    fn wait_accepts_a_resend_after_the_counter_restarted() {
        // The routes were flushed and the counter restarted from 0: seen
        // below the baseline, then at N on the new session.
        let t0 = Instant::now();
        let old = [Baseline {
            since: "t1".into(),
            updates: 3 * N,
            withdraws: 0,
        }];
        let r0 = vec![
            new_session(t0, 200, N / 2, N / 2),
            new_session(t0, 400, N, N),
        ];
        assert!(matches!(
            judge_wait(&[(0, r0)], &restart_spec(t0, &old)),
            Verdict::Done(_)
        ));
    }

    // ── The run's final verdict ─────────────────────────────────────────────

    #[test]
    fn a_tripped_memory_guard_fails_a_run_whose_phases_passed() {
        assert!(run_verdict(Ok(()), true, false).is_err());
        // The guard kills the daemon, so both are latched.
        assert!(run_verdict(Ok(()), true, true).is_err());
    }

    #[test]
    fn a_daemon_that_exited_fails_a_run_whose_phases_passed() {
        assert!(run_verdict(Ok(()), false, true).is_err());
    }

    #[test]
    fn a_run_passes_only_with_nothing_latched() {
        assert_eq!(run_verdict(Ok(()), false, false), Ok(()));
        let e = run_verdict(Err("phase".into()), true, false).expect_err("failed");
        assert!(e.contains("memory guard") && e.contains("phase"), "{e}");
    }
}
