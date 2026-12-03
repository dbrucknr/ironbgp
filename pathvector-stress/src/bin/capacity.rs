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
//! fails the run; the same criteria apply to both daemons.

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
    types::{Origin, OriginateRouteParams},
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
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.State.Pid}}", name])
        .kill_on_drop(true)
        .output()
        .await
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
    at: Instant,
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

fn parse_bird(out: &str, at: Instant) -> Sample {
    let mut s = Sample {
        at,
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

/// Polls every receiver until `stop`; samples accumulate per receiver.
struct Monitor {
    samples: Vec<Arc<Mutex<Vec<Sample>>>>,
    stop: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Monitor {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut samples = Vec::new();
        let mut tasks = Vec::new();
        for i in 0..receivers() {
            let buf = Arc::new(Mutex::new(Vec::new()));
            samples.push(Arc::clone(&buf));
            let stop = Arc::clone(&stop);
            tasks.push(tokio::spawn(async move {
                let name = receiver_container(i);
                while !stop.load(Ordering::Relaxed) {
                    let at = Instant::now();
                    let out = run_cmd(
                        docker(&["exec", &name, "birdc", "show", "protocols", "all", "dut"]),
                        Duration::from_secs(10),
                    )
                    .await
                    .unwrap_or_default();
                    buf.lock().expect("lock").push(parse_bird(&out, at));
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

    fn latest(&self, i: usize) -> Option<Sample> {
        self.samples[i].lock().expect("lock").last().cloned()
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
enum DutHandle {
    Pathvectord {
        child: std::process::Child,
        client: PathvectorClient,
    },
    Gobgp {
        pid: u32,
        client: GoBgpServiceClient<Channel>,
    },
}

impl DutHandle {
    fn pid(&self) -> u32 {
        match self {
            DutHandle::Pathvectord { child, .. } => child.id(),
            DutHandle::Gobgp { pid, .. } => *pid,
        }
    }
}

fn pathvectord_config() -> String {
    let mut s = format!(
        "[daemon]\nlocal_as = {DUT_AS}\nbgp_id = \"10.255.255.1\"\nbgp_port = {DUT_BGP_PORT}\n\
         grpc_port = {PV_GRPC_PORT}\nmetrics_port = {PV_METRICS_PORT}\nfib_install = false\n\
         # Deployment-like: peers keep our routes across a lost session, and a restart\n\
         # holds the sessions until the controller has replayed (CompleteReplay).\n\
         graceful_restart_time = 300\nreplay_timeout = 120\n"
    );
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
            std::fs::write(&conf, pathvectord_config()).map_err(|e| e.to_string())?;
            let log = std::fs::File::create(dir.join(log_name)).map_err(|e| e.to_string())?;
            let child = std::process::Command::new(&args.pathvectord_bin)
                .arg(&conf)
                .env("RUST_LOG", &args.daemon_log)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
                .stderr(Stdio::from(log))
                .spawn()
                .map_err(|e| format!("pathvectord: {e}"))?;
            let pid = child.id();
            let endpoint = format!("http://127.0.0.1:{PV_GRPC_PORT}");
            for _ in 0..150 {
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    break;
                }
                if let Ok(mut c) = PathvectorClient::connect(endpoint.clone())
                    && c.list_peers().await.is_ok()
                {
                    return Ok(DutHandle::Pathvectord { child, client: c });
                }
                sleep(Duration::from_millis(100)).await;
            }
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            Err("pathvectord did not answer gRPC within 15 s".into())
        }
        Dut::Gobgp => {
            let conf = dir.join("gobgpd.conf");
            std::fs::write(&conf, gobgp_config()).map_err(|e| e.to_string())?;
            let conf = std::fs::canonicalize(conf).map_err(|e| e.to_string())?;
            let mount = format!("{}:/etc/gobgp/gobgpd.conf:ro", conf.display());
            let api = format!("127.0.0.1:{GO_GRPC_PORT}");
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
                if gobgp_rib_count(&mut c).await.is_ok() {
                    return Ok(DutHandle::Gobgp { pid, client: c });
                }
                sleep(Duration::from_millis(100)).await;
            }
            Err("gobgpd did not answer gRPC within 15 s".into())
        }
    }
}

async fn stop_dut(dut: Option<DutHandle>, dir: &Path) {
    match dut {
        Some(DutHandle::Pathvectord { mut child, .. }) => {
            let _ = child.kill();
            let _ = child.wait();
        }
        Some(DutHandle::Gobgp { .. }) => {
            if let Ok(out) =
                run_cmd(docker(&["logs", GOBGP_CONTAINER]), Duration::from_secs(30)).await
            {
                let _ = std::fs::write(dir.join("gobgpd.log"), out);
            }
            if let Err(e) = remove_container(GOBGP_CONTAINER).await {
                eprintln!("{e}");
            }
        }
        None => {}
    }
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

/// Polls the daemon's own table until it holds exactly `n` routes.
async fn wait_table(
    dut: &mut DutHandle,
    n: u64,
    from: Instant,
    deadline: Duration,
    guard: &Guard,
) -> Res<()> {
    loop {
        guard.check()?;
        let have = dut_table_size(dut).await?;
        if have == n {
            return Ok(());
        }
        if from.elapsed() > deadline {
            return Err(format!("daemon table holds {have} of {n} at the deadline"));
        }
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

/// What happened at one receiver while waiting for `target` routes.
#[derive(Default, Debug)]
struct Reached {
    /// First Established sample (of a new session, if `new_session`).
    established: Option<Instant>,
    /// First sample holding exactly `target`.
    full: Option<Instant>,
    /// Lowest count seen.
    min_count: u64,
}

/// Waits until every receiver in `which` holds exactly `target` routes.
///
/// `new_session`: the receiver must first show a session whose "since" differs
/// from `old_since[i]` (it reconnected), and counts only from then.
/// Fails on the deadline, on the guard, or if a session that was Established
/// during the wait drops (`allow_drop` false).
#[allow(clippy::too_many_arguments)]
async fn wait_receivers(
    mon: &Monitor,
    guard: &Guard,
    which: &[usize],
    target: u64,
    from: Instant,
    deadline: Duration,
    old_since: Option<&[String]>,
    allow_drop: bool,
    dut_pid: u32,
) -> Res<Vec<Reached>> {
    let mut out: Vec<Reached> = which
        .iter()
        .map(|_| Reached {
            min_count: u64::MAX,
            ..Default::default()
        })
        .collect();
    loop {
        guard.check()?;
        if !Path::new(&format!("/proc/{dut_pid}")).exists() {
            return Err("the daemon under test exited".into());
        }
        let mut done = true;
        for (k, &i) in which.iter().enumerate() {
            let r = &mut out[k];
            r.established = None;
            r.full = None;
            r.min_count = u64::MAX;
            let mut was_up = false;
            // Announcements received before the fresh session: with
            // `old_since`, routes a receiver retained (Graceful Restart) do
            // not count until the new session has sent `target` again.
            let mut base_updates: Option<u64> = None;
            let mut last_updates = 0;
            for s in mon.since(i, from) {
                if s.state == "?" {
                    continue;
                }
                r.min_count = r.min_count.min(s.imported);
                // With `old_since`, only a session that came up after `from`
                // counts: its "Since" differs from the one before.
                let fresh = old_since.is_none_or(|old| s.since != old[i]);
                if s.established() && fresh && base_updates.is_none() {
                    base_updates = Some(last_updates);
                }
                last_updates = s.updates_received;
                let resent = old_since.is_none()
                    || base_updates.is_some_and(|b| {
                        s.updates_received >= b + target
                            || (s.updates_received < b && s.updates_received >= target)
                    });
                if s.established() && fresh {
                    if r.established.is_none() {
                        r.established = Some(s.at);
                    }
                    was_up = true;
                } else if was_up && !allow_drop && !s.established() {
                    return Err(format!(
                        "receiver {i}: session dropped ({}) while waiting for {target} routes, \
                         holding {} at that reading",
                        s.state, s.imported
                    ));
                }
                if r.established.is_some()
                    && s.established()
                    && fresh
                    && resent
                    && s.imported == target
                {
                    r.full = Some(s.at);
                    break;
                }
            }
            if r.full.is_none() {
                done = false;
            }
        }
        if done {
            return Ok(out);
        }
        if from.elapsed() > deadline {
            let detail: Vec<String> = which
                .iter()
                .map(|&i| {
                    let l = mon.latest(i);
                    format!(
                        "receiver {i}: {} with {} routes",
                        l.as_ref().map_or("?", |s| s.state.as_str()),
                        l.as_ref().map_or(0, |s| s.imported)
                    )
                })
                .collect();
            return Err(format!(
                "deadline {deadline:?}: not every receiver reached {target} routes ({})",
                detail.join("; ")
            ));
        }
        sleep(POLL).await;
    }
}

/// Receivers in `which` must stay Established in the session they had, with
/// exactly `count` routes and no withdrawal received, for every sample in
/// `[from, to]`.
fn check_undisturbed(
    mon: &Monitor,
    which: &[usize],
    count: u64,
    since: &[String],
    withdraws: &[u64],
    from: Instant,
    to: Instant,
) -> Res<()> {
    for &i in which {
        for s in mon.since(i, from).into_iter().filter(|s| s.at <= to) {
            if s.state == "?" {
                continue;
            }
            if !s.established() || s.since != since[i] {
                return Err(format!(
                    "receiver {i}: session disturbed ({} since {})",
                    s.state, s.since
                ));
            }
            if s.imported != count {
                return Err(format!(
                    "receiver {i}: held {} routes, expected {count}",
                    s.imported
                ));
            }
            if s.withdraws_received != withdraws[i] {
                return Err(format!(
                    "receiver {i}: received {} withdrawals",
                    s.withdraws_received - withdraws[i]
                ));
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
    let mut dut = start_dut(args, dut_kind, dir, "daemon.log").await?;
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
        upd0.push(updates_sent(&mut dut, i).await.unwrap_or(0));
    }
    let st = Stats::begin(pid);
    let push_res =
        tokio::time::timeout(deadline, push(&mut dut, &prefixes, false, args.batch)).await;
    let api_time = st.t0.elapsed();
    *dut_slot = Some(dut);
    let dut = dut_slot.as_mut().expect("just set");
    push_res.map_err(|_| format!("origination exceeded {deadline:?}"))??;
    // GoBGP answers AddPathStream before it has applied the paths, so the
    // time counts until the daemon's own table holds them all.
    wait_table(dut, n, st.t0, deadline, guard).await?;
    let originate_time = st.t0.elapsed();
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
                    let since: Vec<String> = (0..receivers())
                        .map(|i| mon.latest(i).expect("sampled").since)
                        .collect();
                    for (withdraw, target, label) in
                        [(false, n + u64::from(k), "announce"), (true, n, "withdraw")]
                    {
                        let st = Stats::begin(pid);
                        let t0 = Instant::now();
                        push(dut, &extra, withdraw, args.batch).await?;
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
                        for (i, s) in since.iter().enumerate() {
                            let l = mon.latest(i).expect("sampled");
                            if &l.since != s {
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
            let before: Vec<Sample> = (0..receivers())
                .map(|i| mon.latest(i).expect("sampled"))
                .collect();
            let since: Vec<String> = before.iter().map(|s| s.since.clone()).collect();
            let wd: Vec<u64> = before.iter().map(|s| s.withdraws_received).collect();
            let st = Stats::begin(pid);
            let u0 = updates_sent(dut, 0).await.unwrap_or(0);
            let t0 = Instant::now();
            run_cmd(
                docker(&["exec", &receiver_container(0), "birdc", "restart", "dut"]),
                Duration::from_secs(30),
            )
            .await?;
            let r = wait_receivers(&mon, guard, &[0], n, t0, deadline, Some(&since), false, pid)
                .await
                .map_err(|e| format!("reset: {e}"))?;
            let est = r[0].established.expect("est");
            let full = r[0].full.expect("full");
            m.insert("reset.secs".into(), secs(full - est));
            m.insert("reset.cpu_secs".into(), st.cpu());
            if let Some(u) = updates_sent(dut, 0).await {
                m.insert("reset.updates".into(), u.saturating_sub(u0) as f64);
            }
            check_undisturbed(&mon, &all_receivers()[1..], n, &since, &wd, t0, full)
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
            let since: Vec<String> = (0..receivers())
                .map(|i| mon.latest(i).expect("sampled").since)
                .collect();
            let t_kill = Instant::now();
            // SIGTERM, as a service manager would stop it.
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
            Ok::<_, String>(Some((t_kill, since)))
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
        Some((t_kill, since)) => {
            replay(
                args, dir, guard, m, dut_slot, &mon, n, &prefixes, t_kill, &since,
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
    old_since: &[String],
) -> Res<()> {
    let deadline = Duration::from_secs(args.timeout_secs);
    // Reap the old process.
    if let Some(DutHandle::Pathvectord { mut child, .. }) = dut_slot.take() {
        let waited = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        if waited.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            m.insert("replay.sigterm_ignored".into(), 1.0);
        }
    }
    let stopped = t_kill.elapsed();
    let t_start = Instant::now();
    let mut dut = start_dut(args, Dut::Pathvectord, dir, "daemon-replay.log").await?;
    let pid = dut.pid();
    guard.dut_pid.store(pid, Ordering::Relaxed);
    let st = Stats::begin(pid);
    let push_res =
        tokio::time::timeout(deadline, push(&mut dut, prefixes, false, args.batch)).await;
    *dut_slot = Some(dut);
    push_res.map_err(|_| "replay: origination exceeded the deadline".to_string())??;
    let dut = dut_slot.as_mut().expect("just set");
    wait_table(dut, n, t_start, deadline, guard).await?;
    let pushed = t_start.elapsed();
    complete_replay().await?;
    let released = t_start.elapsed();
    let r = wait_receivers(
        mon,
        guard,
        &all_receivers(),
        n,
        t_start,
        deadline,
        Some(old_since),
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
                guard.dut_pid.store(0, Ordering::Relaxed);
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
