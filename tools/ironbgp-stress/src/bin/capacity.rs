//! `capacity`: `ironbgpd` and `GoBGP` as large route-origination speakers.
//!
//! One daemon under test (DUT) originates N IPv4 prefixes through its own API
//! (`ironbgpd` `OriginateRoutes`, `GoBGP` `AddPathStream`) and advertises them
//! over eBGP to one or two BIRD receivers (`--receivers`). Each receiver's table is read from BIRD itself, so
//! the verdicts never rest on the DUT's own account. See the crate README.
//!
//! Phases, per daemon, scale and run:
//!
//! 1. `originate` — the whole set through the API, no session up.
//! 2. `advertise` — both receivers start; time from Established until each
//!    holds exactly N routes.
//!    The lock window: `ironbgpd_state_lock_{hold,wait}_seconds` scraped
//!    just before the receivers start and once every receiver is full; the
//!    difference, per lock kind, is reported as count, sum and bucket bounds.
//! 3. `change-during-dump` (ironbgpd only) — `--change-dumps` times,
//!    every receiver drops its session (`disable dut` on a second BIRD CLI
//!    socket) and empties, then reconnects (`enable dut`) and takes a full
//!    dump. Once every receiver's CLI shows its session Established,
//!    block/unblock pairs start
//!    every `--change-interval-ms` (at most `--change-concurrency` in flight)
//!    on /32s from 100.64.0.0/10, until the daemon has sent every receiver
//!    End-of-RIB; then `--change-after` pairs as a control. A pair is a
//!    single-route `OriginateRoute`, a wait until every receiver shows the
//!    prefix, `WithdrawOriginatedRoute`, a wait until every receiver shows it
//!    gone. Per call: API latency (start to response) and, per receiver,
//!    visibility latency (start until the receiver's reading that shows the
//!    change returned) with its resolution. One long-lived CLI connection
//!    per receiver polls only the prefixes in flight (`show route <p>/32`),
//!    so the resolution is a few milliseconds; it is reported. A change is
//!    mid-dump if some receiver's CLI showed its session Established in a
//!    reading that returned before the call, and a daemon scrape launched
//!    after the call showed End-of-RIB not yet sent to that receiver;
//!    after-dump if a scrape that returned before it showed every End-of-RIB
//!    sent; otherwise boundary. Each class is reported apart. A change not seen by the
//!    deadline, seen before its call, a session that drops, or a receiver not
//!    back at exactly N fails the phase, as does a dump with no mid-dump
//!    change. Its own lock window runs from every session down to every
//!    receiver full again, excluding the controls.
//! 4. `reset` — receiver 1 restarts its session; time until it holds N again,
//!    while receiver 2 must stay Established with N routes throughout.
//! 5. `burst` — on the full table, announce then withdraw K extra prefixes;
//!    time until both receivers hold N+K, then N.
//! 6. `replay` (ironbgpd only) — restart ironbgpd with its replay gate,
//!    stream the set back, `CompleteReplay`, time until both receivers hold N;
//!    reports the lowest count each receiver showed meanwhile.
//! 7. `gr-expiry` (ironbgpd only, two receivers) — block/unblock changes
//!    while receiver 0's session is lost and its Graceful Restart Time runs
//!    out; see `capacity/events.rs`.
//! 8. `watch-during-changes` (ironbgpd only) — block/unblock changes while
//!    a client reads `WatchRoutes` snapshots of the full table; see
//!    `capacity/events.rs`.
//!
//! Any receiver that does not reach its exact target by the deadline, a
//! session that drops when it should not, or memory falling below the guard
//! fails the run; the same criteria apply to both daemons. The verdicts are
//! pure functions of the recorded readings (`judge_wait`, `judge_undisturbed`),
//! judged by when each reading was taken.

#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Prometheus values arrive as floats.
#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use ironbgp_client::{
    DaemonClient, IronbgpClient,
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
    AddPathRequest, AddPathStreamRequest, AsPathAttribute, Attribute, CommunitiesAttribute,
    DeletePathRequest, Family, GetTableRequest, IpAddressPrefix, ListPeerRequest, NextHopAttribute,
    Nlri, OriginAttribute, Path as GoPath, attribute::Attr,
    go_bgp_service_client::GoBgpServiceClient, nlri::Nlri as NlriOneof,
};

type Res<T> = Result<T, String>;

#[path = "capacity/events.rs"]
mod events;
#[path = "capacity/sessions.rs"]
mod sessions;

// ── Topology ──────────────────────────────────────────────────────────────────

const DUT_AS: u32 = 65_002;
/// The daemon's address as the receivers see it: loopback, or the gateway of
/// `--receiver-network`.
static DUT_ADDR: std::sync::OnceLock<Ipv4Addr> = std::sync::OnceLock::new();
/// The first receiver's address.
static RECEIVER_BASE: std::sync::OnceLock<Ipv4Addr> = std::sync::OnceLock::new();

fn dut_addr() -> Ipv4Addr {
    *DUT_ADDR.get_or_init(|| Ipv4Addr::LOCALHOST)
}
const DUT_BGP_PORT: u16 = 1179;
const IRONBGP_GRPC_PORT: u16 = 59_372;
const GO_GRPC_PORT: u16 = 59_373;
const IRONBGP_METRICS_PORT: u16 = 59_374;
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
/// The next hop IPv6 routes are originated with: this speaker, sent as
/// `IRONBGP_LOCAL_IPV6`. An address would have to resolve in the host's IPv6
/// routing table to make the route eligible (RFC 4271 §9.1.2.1), and a host
/// may have no IPv6 default route; `NEXT_HOP` resolves via the IPv4 one.
const NEXT_HOP_V6: &str = "";
/// ironbgpd's `daemon.local_ipv6`: the next hop of its IPv6 routes
/// toward eBGP.
const IRONBGP_LOCAL_IPV6: &str = "2001:db8:ffff::1";

fn next_hop() -> &'static str {
    match afi() {
        Afi::Ipv4 => NEXT_HOP,
        Afi::Ipv6 => NEXT_HOP_V6,
    }
}
const POLL: Duration = Duration::from_millis(200);

fn receiver_addr(i: usize) -> Ipv4Addr {
    let base = *RECEIVER_BASE.get_or_init(|| Ipv4Addr::new(127, 0, 0, 2));
    Ipv4Addr::from(u32::from(base) + u32::try_from(i).expect("few receivers"))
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

/// The address family of every originated route (`--family`). The sessions
/// stay on IPv4 transport either way; IPv6 routes travel in `MP_REACH_NLRI`
/// (RFC 4760).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Afi {
    Ipv4,
    Ipv6,
}

static AFI: std::sync::OnceLock<Afi> = std::sync::OnceLock::new();

fn afi() -> Afi {
    *AFI.get_or_init(|| Afi::Ipv4)
}

impl Afi {
    /// The family's name: ironbgpd's `afi` metric label, and the
    /// `family` column of the report and `results/capacity.csv`.
    fn label(self) -> &'static str {
        match self {
            Afi::Ipv4 => "ipv4",
            Afi::Ipv6 => "ipv6",
        }
    }
}

/// The family's `afi` label in ironbgpd's metrics.
fn afi_label() -> &'static str {
    afi().label()
}

/// The family's host-route length: the length of every change prefix.
fn host_len() -> u8 {
    match afi() {
        Afi::Ipv4 => 32,
        Afi::Ipv6 => 128,
    }
}

/// The IPv6 address `top` (its first 16 bits) followed by `rest`.
fn v6(top: u16, rest: u128) -> IpAddr {
    IpAddr::V6(Ipv6Addr::from((u128::from(top) << 112) | rest))
}

/// The `i`-th prefix of the base set.
///
/// IPv4: one in 32 is a /24 (from 128.0.0.0/7), the rest are host routes
/// (/32, from 16.0.0.0 up): roughly a blocklist of hosts plus a shorter
/// denylist.
///
/// IPv6, of every 32: 24 /128s (`2a00::/16`, each in its own /64), 7 /64s
/// (`2b00::/16`) and one /48 (`2c00::/16`): hosts, subscriber subnets and
/// sites.
fn base_prefix(i: u32) -> (IpAddr, u8) {
    base_prefix_of(afi(), i)
}

fn base_prefix_of(afi: Afi, i: u32) -> (IpAddr, u8) {
    match afi {
        Afi::Ipv4 if i % 32 == 31 => {
            let k = i / 32;
            (IpAddr::V4(Ipv4Addr::from(0x8000_0000_u32 + (k << 8))), 24)
        }
        Afi::Ipv4 => (IpAddr::V4(Ipv4Addr::from(0x1000_0000_u32 + i)), 32),
        Afi::Ipv6 => match i % 32 {
            31 => (v6(0x2c00, u128::from(i / 32) << 80), 48),
            24..=30 => (v6(0x2b00, u128::from(i) << 64), 64),
            _ => (v6(0x2a00, (u128::from(i) << 64) | 1), 128),
        },
    }
}

/// The `j`-th burst prefix, a host route disjoint from the base set
/// (64.0.0.0 up; `2d00::/16`).
fn burst_prefix(j: u32) -> (IpAddr, u8) {
    match afi() {
        Afi::Ipv4 => (IpAddr::V4(Ipv4Addr::from(0x4000_0000_u32 + j)), 32),
        Afi::Ipv6 => (v6(0x2d00, (u128::from(j) << 64) | 1), 128),
    }
}

fn cidr((a, l): (IpAddr, u8)) -> String {
    format!("{a}/{l}")
}

// ── Arguments ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Dut {
    Ironbgpd,
    Gobgp,
}

impl Dut {
    fn name(self) -> &'static str {
        match self {
            Dut::Ironbgpd => "ironbgpd",
            Dut::Gobgp => "gobgp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Phase {
    Advertise,
    /// ironbgpd only: block/unblock changes through the API during a
    /// fresh table dump (see `change_during_dump`).
    ChangeDuringDump,
    Reset,
    Burst,
    Replay,
    /// ironbgpd only, two receivers: block/unblock changes while the
    /// daemon handles receiver 0's Graceful Restart expiry (`events.rs`).
    GrExpiry,
    /// ironbgpd only: block/unblock changes while a client reads
    /// `WatchRoutes` snapshots of the full table (`events.rs`).
    WatchDuringChanges,
}

#[derive(Parser)]
#[command(about = "Origination capacity: ironbgpd vs GoBGP, two BIRD receivers")]
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// Daemons under test, in order.
    #[arg(long, value_delimiter = ',', default_value = "ironbgpd,gobgp")]
    daemons: Vec<Dut>,
    /// Address family of the originated routes (see `base_prefix`).
    #[arg(long, value_enum, default_value = "ipv4")]
    family: Afi,
    /// Originated prefix counts.
    #[arg(long, value_delimiter = ',', default_value = "1000000,2000000,3000000")]
    scales: Vec<u32>,
    /// Runs per daemon and scale.
    #[arg(long, default_value_t = 2)]
    runs: u32,
    /// Phases after origination (origination always runs, and so does
    /// advertise unless `--sessions-first`): advertise, change-during-dump
    /// (ironbgpd only), reset, burst, replay.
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
    /// Scales at which the replay phase runs (ironbgpd only).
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
    #[arg(long, default_value = "target/release/ironbgpd")]
    ironbgpd_bin: PathBuf,
    #[arg(long, default_value = "h2h-gobgp:4.12.0")]
    gobgp_image: String,
    #[arg(long, default_value = "h2h-bird:3.4.1")]
    bird_image: String,
    /// The Docker network of the receivers. `host` puts them on loopback;
    /// any other network needs `--receiver-base` and `--dut-address` in it.
    #[arg(long, default_value = "host")]
    receiver_network: String,
    /// The first receiver's address (the next one is one higher).
    #[arg(long, default_value = "127.0.0.2")]
    receiver_base: Ipv4Addr,
    /// The daemon's address as the receivers reach it.
    #[arg(long, default_value = "127.0.0.1")]
    dut_address: Ipv4Addr,
    /// Delay added to everything a receiver sends (`tc netem`, in the
    /// receiver container's own network namespace), so the round-trip time
    /// to it grows by this much. Needs a `--receiver-network` other than
    /// `host`.
    #[arg(long)]
    receiver_delay_ms: Option<u32>,
    /// The image whose `tc` adds `--receiver-delay-ms`.
    #[arg(long, default_value = "nicolaka/netshoot:v0.17")]
    netem_image: String,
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
    /// change-during-dump: table dumps per run, each with its own changes.
    #[arg(long, default_value_t = 3)]
    change_dumps: u32,
    /// change-during-dump: milliseconds between the starts of two changes.
    #[arg(long, default_value_t = 20)]
    change_interval_ms: u64,
    /// change-during-dump: most block/unblock pairs in flight at once (each
    /// is one prefix the receiver observers poll).
    #[arg(long, default_value_t = 16)]
    change_concurrency: usize,
    /// change-during-dump: most pairs started during one dump.
    #[arg(long, default_value_t = 1000)]
    change_max: u32,
    /// change-during-dump: pairs started after each dump ended, as a control.
    #[arg(long, default_value_t = 10)]
    change_after: u32,
    /// change-during-dump: blocks made, one every `--change-interval-ms`,
    /// from the moment the receivers drop their sessions, while the daemon
    /// tears them down (their call latency; withdrawn before the next dump).
    #[arg(long, default_value_t = 100)]
    teardown_changes: u32,
    /// Harness validation only: the first block of each run is not sent, but
    /// its prefix is still awaited, so the phase must fail at the deadline.
    #[arg(long, hide = true)]
    change_ghost: bool,
    /// Harness validation only: receiver 0 restarts its session during the
    /// first dump without the judge being told, so the run must fail and name
    /// the session's end, and the changes it delayed must be classed `outage`.
    #[arg(long, hide = true)]
    change_reset: bool,
    /// gr-expiry: the Restart Time receiver 0 advertises, in seconds.
    #[arg(long, default_value_t = 20)]
    gr_restart_time: u32,
    /// ironbgpd's `RUST_LOG`.
    #[arg(long, default_value = "info")]
    daemon_log: String,
    /// An extra `[daemon]` line for ironbgpd, such as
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

fn bird_config(i: usize, extended: bool, cli: bool) -> String {
    format!(
        "router id 10.255.255.{rid};\n\
         {log_time}\
         log stderr all;\n\
         {cli}\
         protocol device {{ }}\n\
         # Host routes, so the recursive next hop resolves via the default route. Nothing exported.\n\
         {igp}\
         protocol bgp dut {{\n\
         {debug}\
         \x20 local {addr} port {port} as {asn};\n\
         \x20 neighbor {dut} port {dut_port} as {dut_as};\n\
         \x20 multihop;\n\
         \x20 connect delay time 1;\n\
         \x20 connect retry time 5;\n\
         \x20 error wait time 1, 10;\n\
         \x20 enable extended messages {ext};\n\
         \x20 {afi} {{ import all; export none; }};\n\
         }}\n",
        log_time = sessions::BIRD_LOG_TIME,
        debug = sessions::BIRD_DEBUG,
        afi = afi_label(),
        igp = match afi() {
            Afi::Ipv4 => "protocol kernel { ipv4 { import all; export none; }; learn; }\n",
            // The receiver's namespace may have no IPv6 default route; a
            // static one resolves the recursive next hop (IRONBGP_LOCAL_IPV6).
            Afi::Ipv6 => "protocol static { ipv6; route ::/0 blackhole; }\n",
        },
        rid = 11 + i,
        addr = receiver_addr(i),
        port = receiver_port(i),
        asn = receiver_as(i),
        dut = dut_addr(),
        dut_port = DUT_BGP_PORT,
        dut_as = DUT_AS,
        ext = if extended { "on" } else { "off" },
        cli = if cli {
            format!("cli \"{CLI_IN_CONTAINER}\";\n")
        } else {
            String::new()
        },
    )
}

async fn start_receiver(args: &Args, i: usize, dir: &Path) -> Res<()> {
    let conf = dir.join(format!("bird-r{i}.conf"));
    let cli = wants_cli(args);
    let text = bird_config(i, args.extended_messages, cli).replace(
        "protocol bgp dut {\n",
        &format!("protocol bgp dut {{\n{}", events::bird_gr_lines(args, i)),
    );
    std::fs::write(&conf, text).map_err(|e| e.to_string())?;
    let conf = std::fs::canonicalize(conf).map_err(|e| e.to_string())?;
    let mount = format!("{}:/etc/bird/bird.conf:ro", conf.display());
    let name = receiver_container(i);
    let mut argv = vec![
        "run".to_string(),
        "-d".into(),
        "--rm".into(),
        "--network".into(),
        args.receiver_network.clone(),
        "--name".into(),
        name.clone(),
        "-v".into(),
        mount,
    ];
    if args.receiver_network != "host" {
        argv.extend(["--ip".into(), receiver_addr(i).to_string()]);
    }
    if cli {
        // A second CLI socket on a host directory, for the route observers.
        let dir = cli_dir(i);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let parent = Path::new(CLI_IN_CONTAINER).parent().expect("has a parent");
        argv.extend([
            "-v".into(),
            format!("{}:{}", dir.display(), parent.display()),
        ]);
    }
    argv.push(args.bird_image.clone());
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    run_cmd(docker(&argv), Duration::from_secs(60)).await?;
    if let Some(ms) = args.receiver_delay_ms {
        // In the receiver's own namespace, so it goes with the container.
        let ns = format!("container:{name}");
        let delay = format!("{ms}ms");
        run_cmd(
            docker(&[
                "run",
                "--rm",
                "--network",
                &ns,
                "--cap-add",
                "NET_ADMIN",
                &args.netem_image,
                "tc",
                "qdisc",
                "add",
                "dev",
                "eth0",
                "root",
                "netem",
                "delay",
                &delay,
                "limit",
                "100000",
            ]),
            Duration::from_secs(60),
        )
        .await?;
    }
    if cli {
        open_cli_socket(i).await?;
    }
    Ok(())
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
    /// The "Since" column: changes whenever the protocol changes state, and
    /// by a millisecond without one. Compare with `same_since`.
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

/// How far apart two readings of "Since" may be and still count as one
/// session.
///
/// **Why they differ at all.** BIRD 3.4.1 keeps a state change's time `t` on
/// its monotonic clock and works out the wall time again at each `show
/// protocols`: `current_real_time() - (current_time() - t)` (`lib/timer.c`,
/// `tm_format_time`). Those are two global atomics that any BIRD thread
/// updates, from two `clock_gettime` calls and two compare-and-swaps
/// (`sysdep/unix/io.c`, `times_update`), so the offset between them varies
/// slightly, and a few microseconds are enough to change the millisecond shown.
///
/// **Too small a value fails a good run**, and is visible. BIRD's source gives
/// no upper bound (a thread can be descheduled between the two clocks), so
/// this is a margin over what was seen: 1 ms, in 4 of the 10,997 pairs of
/// consecutive Established readings in the 47 receiver traces of 2026-12-12 to
/// 2026-12-15, all 4 in one run.
///
/// **Too large a value could hide a replaced session**, but only one that
/// replaced a session no older than this when it was last read: the new
/// "Since" is later than the last reading that showed the old session.
/// Readings start `POLL` apart, so an old session seen in two of them was
/// older than this by the second. This holds
/// however fast the two sides reconnect, which BIRD does not bound: with
/// Graceful Restart it takes a new connection at once
/// (`bgp_incoming_connection_single`).
const SINCE_JITTER_MS: u64 = 5;

/// Milliseconds since midnight of a "Since" written `HH:MM:SS.mmm`, BIRD's
/// default for a protocol (`TM_ISO_SHORT_MS`). `None` for anything else, such
/// as the date BIRD shows once the change is 20 hours old.
fn since_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 12 || b[2] != b':' || b[5] != b':' || b[8] != b'.' {
        return None;
    }
    let number = |digits: &[u8]| {
        digits.iter().try_fold(0, |n, c| {
            c.is_ascii_digit().then(|| n * 10 + u64::from(c - b'0'))
        })
    };
    let (h, m) = (number(&b[..2])?, number(&b[3..5])?);
    let (sec, ms) = (number(&b[6..8])?, number(&b[9..])?);
    (h < 24 && m < 60 && sec < 60).then_some(((h * 60 + m) * 60 + sec) * 1000 + ms)
}

/// Whether two "Since" readings show the same session: equal, or times of
/// day at most `SINCE_JITTER_MS` apart, across midnight too. Readings that
/// are not both times of day must be equal.
fn same_since(a: &str, b: &str) -> bool {
    const DAY_MS: u64 = 86_400_000;
    a == b
        || since_ms(a).zip(since_ms(b)).is_some_and(|(a, b)| {
            let apart = a.abs_diff(b);
            apart.min(DAY_MS - apart) <= SINCE_JITTER_MS
        })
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
/// Owns an ironbgpd process: dropping it kills and reaps the process, so no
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
    Ironbgpd {
        child: ChildGuard,
        client: IronbgpClient,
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
            DutHandle::Ironbgpd { child, .. } => !matches!(child.0.try_wait(), Ok(None)),
            DutHandle::Gobgp { pid, .. } => !Path::new(&format!("/proc/{pid}")).exists(),
        }
    }

    fn pid(&self) -> u32 {
        match self {
            DutHandle::Ironbgpd { child, .. } => child.0.id(),
            DutHandle::Gobgp { pid, .. } => *pid,
        }
    }
}

/// `dir` holds the restart marker, which validation requires with Graceful
/// Restart on (#531); a restart in the same `dir` is then a restart.
fn ironbgpd_config(extra: &[String], dir: &Path) -> String {
    let mut s = format!(
        "[daemon]\nlocal_as = {DUT_AS}\nbgp_id = \"10.255.255.1\"\nbgp_port = {DUT_BGP_PORT}\n\
         grpc_port = {IRONBGP_GRPC_PORT}\nmetrics_port = {IRONBGP_METRICS_PORT}\nfib_install = false\n\
         # Deployment-like: peers keep our routes across a lost session, and a restart\n\
         # holds the sessions until the controller has replayed (CompleteReplay).\n\
         graceful_restart_time = 300\nreplay_timeout = 120\nrestart_marker = \"{}\"\n",
        dir.join("restart-marker").display()
    );
    if afi() == Afi::Ipv6 {
        let _ = writeln!(s, "local_ipv6 = \"{IRONBGP_LOCAL_IPV6}\"");
    }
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
    let dut = dut_addr();
    let mut s = format!(
        "[global.config]\n  as = {DUT_AS}\n  router-id = \"10.255.255.1\"\n  port = {DUT_BGP_PORT}\n\
         \x20 local-address-list = [\"{dut}\"]\n\
         [global.apply-policy.config]\n  default-import-policy = \"accept-route\"\n\
         \x20 default-export-policy = \"accept-route\"\n"
    );
    for i in 0..receivers() {
        let _ = write!(
            s,
            "\n[[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{}\"\n    peer-as = {}\n\
             \x20 [neighbors.transport.config]\n    local-address = \"{dut}\"\n    remote-port = {}\n\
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
        Dut::Ironbgpd => {
            let conf = dir.join("ironbgpd.toml");
            std::fs::write(&conf, ironbgpd_config(&args.daemon_setting, dir))
                .map_err(|e| e.to_string())?;
            let log = std::fs::File::create(dir.join(log_name)).map_err(|e| e.to_string())?;
            let child = ChildGuard(
                std::process::Command::new(&args.ironbgpd_bin)
                    .arg(&conf)
                    .env("RUST_LOG", &args.daemon_log)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
                    .stderr(Stdio::from(log))
                    .spawn()
                    .map_err(|e| format!("ironbgpd: {e}"))?,
            );
            let pid = child.0.id();
            let endpoint = format!("http://127.0.0.1:{IRONBGP_GRPC_PORT}");
            for _ in 0..150 {
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    break;
                }
                if let Ok(mut c) = IronbgpClient::connect(endpoint.clone())
                    && let Ok(Ok(_)) =
                        tokio::time::timeout(Duration::from_secs(2), c.list_peers()).await
                {
                    return Ok(DutHandle::Ironbgpd { child, client: c });
                }
                sleep(Duration::from_millis(100)).await;
            }
            // Dropping `child` kills and reaps it.
            Err("ironbgpd did not answer gRPC within 15 s".into())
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

fn go_path((addr, len): (IpAddr, u8), withdraw: bool) -> GoPath {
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

fn ironbgp_route(p: (IpAddr, u8)) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: cidr(p),
        next_hop: next_hop().to_owned(),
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
    prefixes: &[(IpAddr, u8)],
    withdraw: bool,
    batch: usize,
) -> Res<()> {
    match dut {
        DutHandle::Ironbgpd { client, .. } => {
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
                        .originate_routes(chunk.iter().map(|p| ironbgp_route(*p)).collect())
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
        DutHandle::Ironbgpd { .. } => {
            let m = scrape_metrics().await?;
            metric(
                &m,
                &format!("ironbgpd_bgp_originated_routes{{afi=\"{}\"}}", afi_label()),
            )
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
        DutHandle::Ironbgpd { .. } => {
            let m = scrape_metrics().await.ok()?;
            metric(
                &m,
                &format!(
                    "ironbgpd_bgp_updates_sent_total{{peer=\"{}\"}}",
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
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", IRONBGP_METRICS_PORT))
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
    detail: RunDetail,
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

/// The first receiver whose session in `after` is not the one in `before`.
fn first_replaced(before: &[Baseline], after: &[Baseline]) -> Option<usize> {
    before
        .iter()
        .zip(after)
        .position(|(b, a)| !same_since(&b.since, &a.since))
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
            let fresh = spec
                .old
                .is_none_or(|old| !same_since(&s.since, &old[i].since));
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
                    Some(u) if !same_since(u, &s.since) && !spec.allow_drop => {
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
        if !s.established() || !same_since(&s.since, &first.since) || s.imported != target {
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
        if !s.established() || !same_since(&s.since, since) {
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

#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::too_many_arguments
)]
async fn one_run(
    args: &Args,
    dut_kind: Dut,
    scale: u32,
    dir: &Path,
    guard: &Guard,
    m: &mut RunMetrics,
    detail: &mut RunDetail,
    dut_slot: &mut Option<DutHandle>,
) -> Res<()> {
    let deadline = Duration::from_secs(args.timeout_secs);
    let prefixes: Vec<(IpAddr, u8)> = (0..scale).map(base_prefix).collect();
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
        if dut_kind == Dut::Ironbgpd {
            complete_replay().await?;
        }
        let mon = Monitor::start();
        let t0 = Instant::now();
        detail.sessions.open("live advertise", &all_receivers(), t0);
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
        detail.sessions.close();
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
        // Release an ironbgpd's held sessions. Reading the instance id
        // through `originated_routes` would list the whole table; ask for one
        // page instead.
        if let DutHandle::Ironbgpd { .. } = dut {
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
            // Lock holds from here to every receiver full are the dump's.
            let lock0 = lock_scrape(dut).await;
            let t0 = Instant::now();
            detail.sessions.open("advertise", &all_receivers(), t0);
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
            if let (Some(a), Some(b)) = (lock_scrape(dut).await, lock0) {
                let h = lock_diff(&b, &a);
                record_lock_summary(m, "advertise", &h);
                detail.locks.push(("advertise".into(), h));
            }
            sleep(Duration::from_secs(2)).await;
            detail.sessions.close();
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

        // ── 2b. Changes during a fresh dump (ironbgpd) ───────────────────
        if args.phases.contains(&Phase::ChangeDuringDump) {
            change_during_dump(args, dut, &mon, guard, pid, n, dir, m, detail)
                .await
                .map_err(|e| format!("change-during-dump: {e}"))?;
        }

        // ── 2c. WatchRoutes snapshots during changes (ironbgpd) ──────────
        if args.phases.contains(&Phase::WatchDuringChanges) {
            if dut_kind == Dut::Ironbgpd {
                events::watch_during_changes(args, dut, guard, pid, n, dir, m, detail)
                    .await
                    .map_err(|e| format!("watch-during-changes: {e}"))?;
            } else {
                println!(
                    "  watch-during-changes: skipped ({} only)",
                    Dut::Ironbgpd.name()
                );
            }
        }

        // ── 2d. A Graceful Restart expiry (ironbgpd) ─────────────────────
        if args.phases.contains(&Phase::GrExpiry) {
            if dut_kind == Dut::Ironbgpd {
                events::gr_expiry(args, dut, &mon, guard, pid, n, dir, m, detail)
                    .await
                    .map_err(|e| format!("gr-expiry: {e}"))?;
            } else {
                println!(
                    "  gr-expiry: skipped ({} has no lock metrics)",
                    dut_kind.name()
                );
            }
        }

        // ── 3. Bursts ───────────────────────────────────────────────────────
        if args.phases.contains(&Phase::Burst) && args.burst_scales.contains(&scale) {
            detail
                .sessions
                .open("burst", &all_receivers(), Instant::now());
            for &k in &args.bursts {
                let extra: Vec<(IpAddr, u8)> = (0..k).map(burst_prefix).collect();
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
                        // The sessions must not have been reset by the burst:
                        // "since" changes with every state change, so a
                        // reading after the wait with the baseline's "since"
                        // shows the session held throughout.
                        let after = take_baselines(&mon)
                            .await
                            .map_err(|e| format!("burst {k} {label}: {e}"))?;
                        if let Some(i) = first_replaced(&base, &after) {
                            return Err(format!("burst {k} {label}: receiver {i} session reset"));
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

        detail.sessions.close();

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
            // The harness ends receiver 0's session once; the others must hold
            // throughout.
            detail.sessions.open_reset("reset", 0, t0);
            detail.sessions.open("reset", &all_receivers()[1..], t0);
            detail.sessions.close();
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

        // ── 5. Replay after restart (ironbgpd) ───────────────────────────
        if args.phases.contains(&Phase::Replay)
            && args.replay_scales.contains(&scale)
            && dut_kind == Dut::Ironbgpd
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
    let endpoint = format!("http://127.0.0.1:{IRONBGP_GRPC_PORT}");
    let ch = Channel::from_shared(endpoint)
        .map_err(|e| e.to_string())?
        .connect()
        .await
        .map_err(|e| e.to_string())?;
    let mut orig =
        ironbgp_proto::origination_service_client::OriginationServiceClient::new(ch.clone())
            .max_decoding_message_size(16 << 20);
    let page = orig
        .list_originated_routes(ironbgp_proto::ListOriginatedRoutesRequest {
            page_size: 1,
            page_token: String::new(),
        })
        .await
        .map_err(|e| format!("ListOriginatedRoutes: {e}"))?
        .into_inner();
    let mut peers = ironbgp_proto::peer_service_client::PeerServiceClient::new(ch);
    let outcome = peers
        .complete_replay(ironbgp_proto::CompleteReplayRequest {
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
mod ironbgp_proto {
    include!(concat!(env!("OUT_DIR"), "/ironbgp.v1.rs"));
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
    prefixes: &[(IpAddr, u8)],
    t_kill: Instant,
    old: &[Baseline],
) -> Res<()> {
    let deadline = Duration::from_secs(args.timeout_secs);
    // Reap the old process.
    if let Some(DutHandle::Ironbgpd { mut child, .. }) = dut_slot.take() {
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
    *dut_slot = Some(start_dut(args, Dut::Ironbgpd, dir, "daemon-replay.log").await?);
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

// ── Changes during a dump (ironbgpd) ──────────────────────────────────────
//
// What a blocking controller sees while a peer takes the full table: it blocks
// a prefix (`OriginateRoute`), waits until the receiver shows it, and unblocks
// it (`WithdrawOriginatedRoute`). Each dump is fresh: every receiver drops its
// session (`disable dut`), empties, and reconnects (`enable dut`). Changes
// start on a fixed cadence once every receiver shows its session Established
// (read on the receiver's CLI, as `/metrics` can stall during a dump), on /32s
// from 100.64.0.0/10. One long-lived connection per receiver to a second BIRD
// CLI socket polls exactly the prefixes in flight (`show route <p>/32`, tens of
// microseconds each), so a change is timed to a few milliseconds. Whether the
// dump was still running when a change was made is read from the daemon's
// End-of-RIB histogram (`ironbgpd_bgp_initial_export_seconds`), scraped
// every few milliseconds; those are the daemon's own account, used only to
// classify changes, never for a verdict.

/// BIRD's second CLI socket inside each receiver container.
const CLI_IN_CONTAINER: &str = "/ironbgp-sock/bird.ctl";
/// Pause between two rounds of a receiver's route observer.
const PROBE_GAP: Duration = Duration::from_millis(1);
/// Pause between two scrapes of the daemon's dump state.
const DUMP_PROBE_GAP: Duration = Duration::from_millis(5);
/// Longest wait for one BIRD CLI reply.
const CLI_LIMIT: Duration = Duration::from_secs(10);

fn wants_cli(args: &Args) -> bool {
    args.phases.iter().any(|p| {
        matches!(
            p,
            Phase::ChangeDuringDump | Phase::GrExpiry | Phase::WatchDuringChanges
        )
    })
}

/// Host directory holding the receivers' CLI sockets. Short, because a socket
/// path is limited to 108 bytes.
fn cli_root() -> PathBuf {
    std::env::temp_dir().join(format!("ironbgp-capacity-{}", std::process::id()))
}

fn cli_dir(i: usize) -> PathBuf {
    cli_root().join(format!("r{i}"))
}

/// The `k`-th change prefix: a host route from 100.64.0.0/10 (IPv6:
/// `fd64::/16`), disjoint from the base set (16.0.0.0 up and 128.0.0.0/7;
/// `2a00::/16` to `2c00::/16`) and the burst set (64.0.0.0 up; `2d00::/16`).
fn change_prefix(k: u32) -> IpAddr {
    assert!(k < (1 << 22) - 1, "change prefixes exhausted");
    match afi() {
        Afi::Ipv4 => IpAddr::V4(Ipv4Addr::from(0x6440_0001_u32 + k)),
        Afi::Ipv6 => v6(0xfd64, u128::from(k) + 1),
    }
}

/// The `j`-th block made during dump `dump`'s teardown: from 100.127.0.0/16
/// (IPv6: `fd7f::/16`), disjoint from the change prefixes' first 2^22.
fn teardown_prefix(dump: u32, j: u32) -> IpAddr {
    match afi() {
        Afi::Ipv4 => IpAddr::V4(Ipv4Addr::from(0x647f_0000_u32 + (dump << 10) + j)),
        Afi::Ipv6 => v6(0xfd7f, (u128::from(dump) << 32) | (u128::from(j) + 1)),
    }
}

/// Makes receiver `i`'s CLI socket usable from the host: BIRD creates it as
/// root with mode 0660.
async fn open_cli_socket(i: usize) -> Res<()> {
    let mut last = String::new();
    for _ in 0..100 {
        match run_cmd(
            docker(&[
                "exec",
                &receiver_container(i),
                "chmod",
                "666",
                CLI_IN_CONTAINER,
            ]),
            Duration::from_secs(10),
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(e) => last = e,
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("receiver {i}: CLI socket not ready: {last}"))
}

/// A BIRD reply line's code and whether it ends the reply: `"0000 "` is
/// `(0, true)`, `"1007-…"` is `(1007, false)`, a continuation (`" …"`) has none.
fn reply_code(l: &str) -> Option<(u32, bool)> {
    let code = l.get(..4)?;
    if !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code = code.parse().ok()?;
    match l.as_bytes().get(4) {
        None | Some(b' ') => Some((code, true)),
        Some(b'-') => Some((code, false)),
        _ => None,
    }
}

/// Whether a `show route <a>/<host_len>` reply lists the route. BIRD answers
/// `8001 Network not found` when it holds none.
fn shows_route(lines: &[String], a: IpAddr) -> bool {
    let want = format!("{a}/{}", host_len());
    lines.iter().any(|l| {
        let body = if reply_code(l).is_some() {
            l.get(5..).unwrap_or("")
        } else {
            l.as_str()
        };
        body.split_whitespace().next() == Some(want.as_str())
    })
}

/// One connection to a receiver's CLI socket, speaking BIRD's numbered replies.
struct BirdCli {
    r: tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
    w: tokio::net::unix::OwnedWriteHalf,
}

impl BirdCli {
    async fn connect(i: usize) -> Res<Self> {
        let path = cli_dir(i).join("bird.ctl");
        let stream = tokio::net::UnixStream::connect(&path)
            .await
            .map_err(|e| format!("receiver {i} CLI socket: {e}"))?;
        let (r, w) = stream.into_split();
        let mut cli = Self {
            r: tokio::io::BufReader::new(r),
            w,
        };
        cli.reply().await?;
        Ok(cli)
    }

    /// Runs `cmd`; a reply ending in an error code (8xxx, 9xxx) is an
    /// error, except `8001 Network not found`, the answer for no route.
    async fn cmd(&mut self, cmd: &str) -> Res<Vec<String>> {
        self.w
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .map_err(|e| format!("BIRD CLI: {e}"))?;
        self.reply().await
    }

    async fn reply(&mut self) -> Res<Vec<String>> {
        use tokio::io::AsyncBufReadExt as _;
        let read = async {
            let mut lines = Vec::new();
            loop {
                let mut l = String::new();
                if self
                    .r
                    .read_line(&mut l)
                    .await
                    .map_err(|e| format!("BIRD CLI: {e}"))?
                    == 0
                {
                    return Err("BIRD closed the CLI socket".to_string());
                }
                let l = l.trim_end_matches(['\n', '\r']).to_string();
                let code = reply_code(&l);
                lines.push(l);
                if let Some((c, true)) = code {
                    return if c >= 8000 && c != 8001 {
                        Err(format!("BIRD: {}", lines.last().expect("pushed")))
                    } else {
                        Ok(lines)
                    };
                }
            }
        };
        tokio::time::timeout(CLI_LIMIT, read)
            .await
            .map_err(|_| format!("BIRD CLI: no reply within {CLI_LIMIT:?}"))?
    }
}

/// One reading of whether a receiver holds a change prefix.
#[derive(Clone, Copy, Debug)]
struct Probe {
    /// When the query was sent; the route state it shows is no earlier.
    at: Instant,
    /// When the reply arrived; the route state it shows is no later.
    done: Instant,
    present: bool,
}

/// The prefixes one receiver's observer polls, and what it saw.
#[derive(Default)]
struct RouteWatch {
    probes: Mutex<BTreeMap<IpAddr, Vec<Probe>>>,
    /// Return of the first reading of the `dut` protocol that showed it
    /// Established: the session was up no later than this.
    established: Mutex<Option<Instant>>,
    error: Mutex<Option<String>>,
}

impl RouteWatch {
    fn add(&self, a: IpAddr) {
        self.probes.lock().expect("lock").insert(a, Vec::new());
    }
    fn remove(&self, a: IpAddr) {
        self.probes.lock().expect("lock").remove(&a);
    }
    fn of(&self, a: IpAddr) -> Vec<Probe> {
        self.probes
            .lock()
            .expect("lock")
            .get(&a)
            .cloned()
            .unwrap_or_default()
    }
    fn failed(&self) -> Option<String> {
        self.error.lock().expect("lock").clone()
    }
    fn established(&self) -> Option<Instant> {
        *self.established.lock().expect("lock")
    }
}

/// Whether a `show protocols dut` reply shows the session Established.
fn shows_established(lines: &[String]) -> bool {
    lines.iter().any(|l| {
        let body = if reply_code(l).is_some() {
            l.get(5..).unwrap_or("")
        } else {
            l.as_str()
        };
        let w: Vec<&str> = body.split_whitespace().collect();
        w.first() == Some(&"dut") && w.contains(&"Established")
    })
}

/// Polls every prefix in `w` at receiver `i`, one query at a time over one
/// connection, `PROBE_GAP` between rounds, until `stop`. Each probe is
/// stamped with when its query was sent and when its reply arrived. Until the
/// session is first seen Established, each round also reads the protocol.
async fn watch_routes(i: usize, w: Arc<RouteWatch>, stop: Arc<AtomicBool>) {
    let res: Res<()> = async {
        let mut cli = BirdCli::connect(i).await?;
        while !stop.load(Ordering::Relaxed) {
            if w.established().is_none() {
                let lines = cli.cmd("show protocols dut").await?;
                let done = Instant::now();
                if shows_established(&lines) {
                    *w.established.lock().expect("lock") = Some(done);
                }
            }
            let addrs: Vec<IpAddr> = w.probes.lock().expect("lock").keys().copied().collect();
            for a in addrs {
                let at = Instant::now();
                let lines = cli.cmd(&format!("show route {a}/{}", host_len())).await?;
                let done = Instant::now();
                let present = shows_route(&lines, a);
                if let Some(v) = w.probes.lock().expect("lock").get_mut(&a) {
                    v.push(Probe { at, done, present });
                }
            }
            sleep(PROBE_GAP).await;
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        *w.error.lock().expect("lock") = Some(format!("receiver {i} route observer: {e}"));
    }
}

/// When a receiver showed a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    /// Launch of the probe that showed it.
    at: Instant,
    /// Return of that probe: the change was visible no later than this.
    done: Instant,
    /// How long before `done` the change may have become visible: since the
    /// call, or since the last probe that did not show it was launched,
    /// whichever is later.
    resolution: Duration,
}

/// Judges when probes `probes` (in time order) first showed the prefix
/// `want` (present for a block, absent for an unblock) after a call made at
/// `t`. A probe that returned at or before `t` must still show the prior
/// state: a change seen before it was made is a fault (a stale prefix, a lost
/// route). A first showing in a probe that returned after `t + deadline`
/// fails, however soon it is inspected; so does a probe launched after the
/// deadline that still shows the prior state. `Pending` otherwise.
fn judge_change(probes: &[Probe], t: Instant, want: bool, deadline: Duration) -> Verdict<Seen> {
    let end = t + deadline;
    let state = |p: bool| if p { "present" } else { "absent" };
    let mut prev_at: Option<Instant> = None;
    for p in probes {
        if p.present == want {
            if p.done <= t {
                return Verdict::Failed(format!(
                    "already {} in a reading that returned before the call",
                    state(want)
                ));
            }
            if p.done > end {
                return Verdict::Failed(format!(
                    "first {} in a reading that returned {:.3} s after the call, past the \
                     deadline {deadline:?}",
                    state(want),
                    secs(p.done - t)
                ));
            }
            let from = prev_at.map_or(t, |a| a.max(t));
            return Verdict::Done(Seen {
                at: p.at,
                done: p.done,
                resolution: p.done.saturating_duration_since(from),
            });
        }
        if p.at > end {
            return Verdict::Failed(format!(
                "still {} {:.3} s after the call, past the deadline {deadline:?}",
                state(!want),
                secs(p.at - t)
            ));
        }
        prev_at = Some(p.at);
    }
    Verdict::Pending
}

/// Waits until every receiver shows `want` for `a` after a call at `t`; see
/// `judge_change`. For an unblock, `from[i]` is the launch of the probe that
/// showed the block at receiver `i`: earlier probes are not considered.
async fn await_change(
    watches: &[Arc<RouteWatch>],
    a: IpAddr,
    t: Instant,
    want: bool,
    deadline: Duration,
    from: Option<&[Instant]>,
) -> Res<Vec<Seen>> {
    let mut out = Vec::with_capacity(watches.len());
    for (i, w) in watches.iter().enumerate() {
        loop {
            if let Some(e) = w.failed() {
                return Err(e);
            }
            let probes: Vec<Probe> = w
                .of(a)
                .into_iter()
                .filter(|p| from.is_none_or(|f| p.at >= f[i]))
                .collect();
            match judge_change(&probes, t, want, deadline) {
                Verdict::Done(s) => {
                    out.push(s);
                    break;
                }
                Verdict::Failed(e) => return Err(format!("receiver {i}: {e}")),
                Verdict::Pending if t.elapsed() > deadline + OBSERVER_GRACE => {
                    return Err(format!(
                        "receiver {i}: no reading reached the deadline within \
                         {OBSERVER_GRACE:?} after it (observer stalled)"
                    ));
                }
                Verdict::Pending => sleep(PROBE_GAP).await,
            }
        }
    }
    Ok(out)
}

/// Whether the dump was running when a change was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DumpClass {
    /// Some receiver was Established and not yet sent End-of-RIB.
    Mid,
    /// Every receiver had been sent End-of-RIB.
    After,
    /// Neither shown (the dump ended within a scrape of the call).
    Boundary,
    /// A receiver had no session while the change was under way: its time is
    /// the outage's, not the daemon's (`sessions.rs`).
    Outage,
}

impl DumpClass {
    fn name(self) -> &'static str {
        match self {
            DumpClass::Mid => "mid-dump",
            DumpClass::After => "after-dump",
            DumpClass::Boundary => "boundary",
            DumpClass::Outage => "outage",
        }
    }
}

/// One scrape of the daemon's per-receiver session and End-of-RIB state.
#[derive(Clone, Debug)]
struct DumpProbe {
    at: Instant,
    done: Instant,
    /// End-of-RIB sent since the dump began, per receiver.
    eor: Vec<bool>,
}

/// Classifies a change made at `t`. Mid-dump needs proof that some
/// receiver `i` was being sent its dump at `t`: its own CLI showed its session
/// Established in a reading that returned by `t` (`up[i]`), and a daemon
/// scrape launched at or after `t` showed End-of-RIB not yet sent to it
/// (End-of-RIB happens once per session, so that dump was running at `t`).
/// After-dump needs a scrape that returned by `t` showing every receiver's
/// End-of-RIB. Anything else is boundary.
fn classify(probes: &[DumpProbe], up: &[Option<Instant>], t: Instant) -> DumpClass {
    let dumping = |i: usize| {
        up.get(i).copied().flatten().is_some_and(|u| u <= t)
            && probes
                .iter()
                .any(|p| p.at >= t && p.eor.get(i).is_some_and(|&e| !e))
    };
    if (0..up.len()).any(dumping) {
        DumpClass::Mid
    } else if probes
        .iter()
        .any(|p| p.done <= t && !p.eor.is_empty() && p.eor.iter().all(|&e| e))
    {
        DumpClass::After
    } else {
        DumpClass::Boundary
    }
}

fn eor_counts(text: &str) -> Vec<f64> {
    let s = parse_prom(text);
    all_receivers()
        .iter()
        .map(|&i| {
            prom_value(
                &s,
                "ironbgpd_bgp_initial_export_seconds_count",
                &[
                    ("peer", &receiver_addr(i).to_string()),
                    ("afi", afi_label()),
                ],
            )
            .unwrap_or(0.0)
        })
        .collect()
}

fn sessions_up(text: &str) -> Vec<bool> {
    let s = parse_prom(text);
    all_receivers()
        .iter()
        .map(|&i| {
            prom_value(
                &s,
                "ironbgpd_bgp_session_up",
                &[("peer", &receiver_addr(i).to_string())],
            ) == Some(1.0)
        })
        .collect()
}

/// Scrapes the daemon's session and End-of-RIB state every
/// `DUMP_PROBE_GAP` until `stop`; End-of-RIB counts beyond `eor_base`.
/// A failed scrape is skipped (it proves nothing either way).
async fn probe_dump(
    eor_base: Vec<f64>,
    out: Arc<Mutex<Vec<DumpProbe>>>,
    stop: Arc<AtomicBool>,
    daemon_eor: bool,
) {
    while daemon_eor && !stop.load(Ordering::Relaxed) {
        let at = Instant::now();
        if let Ok(text) = scrape_metrics().await {
            let done = Instant::now();
            let eor = eor_counts(&text)
                .iter()
                .zip(&eor_base)
                .map(|(c, b)| c > b)
                .collect();
            out.lock().expect("lock").push(DumpProbe { at, done, eor });
        }
        sleep(DUMP_PROBE_GAP).await;
    }
}

/// For a DUT without an End-of-RIB metric (`GoBGP`): the monitor's readings
/// since `t_on`, with "End-of-RIB" meaning the receiver has imported at least
/// `n` routes on an Established session. Later than the DUT's own End-of-RIB
/// by the receiver's import lag and up to one `POLL`.
fn receiver_probes(mon: &Monitor, t_on: Instant, n: u64) -> Vec<DumpProbe> {
    let per: Vec<Vec<Sample>> = all_receivers()
        .iter()
        .map(|&i| mon.since(i, t_on))
        .collect();
    let mut out = Vec::new();
    // One probe per reading of receiver 0, with every receiver's latest
    // reading up to it.
    for s0 in per.first().into_iter().flatten() {
        let eor = per
            .iter()
            .map(|v| {
                v.iter()
                    .filter(|s| s.done <= s0.done)
                    .any(|s| s.established() && s.imported >= n)
            })
            .collect();
        out.push(DumpProbe {
            at: s0.at,
            done: s0.done,
            eor,
        });
    }
    out
}

fn dump_ended(probes: &Mutex<Vec<DumpProbe>>) -> bool {
    probes
        .lock()
        .expect("lock")
        .last()
        .is_some_and(|p| p.eor.iter().all(|&e| e))
}

/// One block or unblock call.
#[derive(Clone, Debug)]
struct ChangeRecord {
    /// Which dump of the run (from 1).
    dump: u32,
    prefix: IpAddr,
    block: bool,
    /// Call start.
    start: Instant,
    /// Call start, after the receivers were told to reconnect.
    after_enable: Duration,
    /// Call start to response.
    api: Duration,
    /// Per receiver: call start until the probe that showed the change returned.
    vis: Vec<Duration>,
    /// Per receiver: that probe's resolution (see `Seen`).
    res: Vec<Duration>,
    class: DumpClass,
}

/// The API a change is made through: ironbgpd's origination service, or
/// `GoBGP`'s `AddPath`/`DeletePath` (one path per call, as a controller would).
#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one per change task; never stored in bulk
enum ChangeApi {
    Ironbgpd(IronbgpClient),
    Gobgp(GoBgpServiceClient<Channel>),
}

/// Awaits `fut`, giving up after `limit`: a daemon that keeps its API
/// connection open but never answers must fail the run, not hang it.
async fn within<T>(limit: Duration, what: &str, fut: impl Future<Output = Res<T>>) -> Res<T> {
    tokio::time::timeout(limit, fut)
        .await
        .unwrap_or_else(|_| Err(format!("{what}: no answer within {limit:?}")))
}

/// Joins `task`, aborting it after `limit`.
async fn join_within<T>(
    limit: Duration,
    what: &str,
    task: tokio::task::JoinHandle<Res<T>>,
) -> Res<T> {
    let abort = task.abort_handle();
    let Ok(joined) = tokio::time::timeout(limit, task).await else {
        abort.abort();
        return Err(format!("{what}: not done within {limit:?}"));
    };
    joined.map_err(|e| format!("{what}: {e}"))?
}

impl ChangeApi {
    /// Originates (or adds) `a` as a host route; fails if the daemon has
    /// not answered within `limit`.
    async fn block(&mut self, a: IpAddr, limit: Duration) -> Res<()> {
        let p = cidr((a, host_len()));
        within(limit, &format!("block {p}"), self.block_unbounded(a)).await
    }

    /// Withdraws (or deletes) `a`'s host route; fails if the daemon has not
    /// answered within `limit`.
    async fn unblock(&mut self, a: IpAddr, limit: Duration) -> Res<()> {
        let p = cidr((a, host_len()));
        within(limit, &format!("unblock {p}"), self.unblock_unbounded(a)).await
    }

    async fn block_unbounded(&mut self, a: IpAddr) -> Res<()> {
        let p = cidr((a, host_len()));
        match self {
            Self::Ironbgpd(c) => c
                .originate_route(ironbgp_route((a, host_len())))
                .await
                .map(|_| ())
                .map_err(|e| format!("OriginateRoute {p}: {e}")),
            Self::Gobgp(c) => c
                .add_path(AddPathRequest {
                    table_type: 1,
                    vrf_id: String::new(),
                    path: Some(go_path((a, host_len()), false)),
                })
                .await
                .map(|_| ())
                .map_err(|e| format!("AddPath {p}: {e}")),
        }
    }

    async fn unblock_unbounded(&mut self, a: IpAddr) -> Res<()> {
        let p = cidr((a, host_len()));
        match self {
            Self::Ironbgpd(c) => c
                .withdraw_originated_route(&p)
                .await
                .map_err(|e| format!("WithdrawOriginatedRoute {p}: {e}")),
            Self::Gobgp(c) => c
                .delete_path(DeletePathRequest {
                    table_type: 1,
                    vrf_id: String::new(),
                    family: Some(Family { afi: 1, safi: 1 }),
                    path: Some(go_path((a, host_len()), false)),
                    uuid: Vec::new(),
                })
                .await
                .map(|_| ())
                .map_err(|e| format!("DeletePath {p}: {e}")),
        }
    }
}

/// Blocks `a`, waits until every receiver shows it, unblocks it, and waits
/// until every receiver shows it gone. With `ghost`, the block is not sent:
/// the harness check that a change never seen fails the phase.
async fn change_pair(
    mut client: ChangeApi,
    watches: Vec<Arc<RouteWatch>>,
    (dump, t_on): (u32, Instant),
    a: IpAddr,
    deadline: Duration,
    ghost: bool,
) -> Res<Vec<ChangeRecord>> {
    for w in &watches {
        w.add(a);
    }
    let res = async {
        let prefix = cidr((a, host_len()));
        let record = |block, start: Instant, api, seen: &[Seen]| ChangeRecord {
            dump,
            prefix: a,
            block,
            start,
            after_enable: start.saturating_duration_since(t_on),
            api,
            vis: seen.iter().map(|s| s.done - start).collect(),
            res: seen.iter().map(|s| s.resolution).collect(),
            class: DumpClass::Boundary,
        };
        let t_b = Instant::now();
        if !ghost {
            client.block(a, deadline).await?;
        }
        let api_b = t_b.elapsed();
        let seen_b = await_change(&watches, a, t_b, true, deadline, None)
            .await
            .map_err(|e| format!("block of {prefix}: {e}"))?;
        let t_u = Instant::now();
        client.unblock(a, deadline).await?;
        let api_u = t_u.elapsed();
        let from: Vec<Instant> = seen_b.iter().map(|s| s.at).collect();
        let seen_u = await_change(&watches, a, t_u, false, deadline, Some(&from))
            .await
            .map_err(|e| format!("unblock of {prefix}: {e}"))?;
        Ok(vec![
            record(true, t_b, api_b, &seen_b),
            record(false, t_u, api_u, &seen_u),
        ])
    }
    .await;
    for w in &watches {
        w.remove(a);
    }
    res
}

/// Judges whether receiver `i` kept one session from its first Established
/// reading launched at or after `from` up to its first reading launched at or
/// after `to`: every reading in that span succeeded, was Established with the
/// same "since", and left at most `MAX_GAP` unobserved. An unblock shown as
/// absent proves nothing if the session dropped meanwhile. `Pending` until a
/// reading at or after `to` exists.
fn judge_session_held(i: usize, samples: &[Sample], from: Instant, to: Instant) -> Verdict<()> {
    let Some(first) = samples.iter().position(|s| s.at >= from && s.established()) else {
        return if samples.iter().any(|s| s.at >= to) {
            Verdict::Failed(format!("receiver {i}: never seen Established"))
        } else {
            Verdict::Pending
        };
    };
    let anchor = &samples[first];
    let mut prev = anchor;
    for s in &samples[first..] {
        if unobserved(prev, s) > MAX_GAP {
            return Verdict::Failed(format!(
                "receiver {i}: unobserved from +{:.2} s to +{:.2} s",
                offset(prev, from),
                secs(s.done.saturating_duration_since(from))
            ));
        }
        if s.state == "?" {
            return Verdict::Failed(format!(
                "receiver {i}: reading failed at +{:.2} s",
                offset(s, from)
            ));
        }
        if !s.established() || !same_since(&s.since, &anchor.since) {
            return Verdict::Failed(format!(
                "receiver {i}: session dropped or replaced ({} since {}) at +{:.2} s",
                s.state,
                s.since,
                offset(s, from)
            ));
        }
        if s.at >= to {
            return Verdict::Done(());
        }
        prev = s;
    }
    Verdict::Pending
}

fn alive(guard: &Guard, pid: u32) -> Res<()> {
    guard.check()?;
    if Path::new(&format!("/proc/{pid}")).exists() {
        Ok(())
    } else {
        Err("the daemon under test exited".into())
    }
}

/// Waits until every receiver shows, in a reading launched after `t`, its
/// session down and no routes.
async fn wait_receivers_empty(mon: &Monitor, t: Instant, deadline: Duration) -> Res<()> {
    for i in all_receivers() {
        loop {
            if mon
                .since(i, t)
                .iter()
                .any(|s| s.state != "?" && !s.established() && s.imported == 0)
            {
                break;
            }
            if t.elapsed() > deadline {
                return Err(format!(
                    "receiver {i}: not down and empty within {deadline:?} of `disable dut`"
                ));
            }
            sleep(POLL / 4).await;
        }
    }
    Ok(())
}

/// Scrapes until `ok` holds for the daemon's metrics; returns that scrape.
async fn wait_metrics(
    what: &str,
    deadline: Duration,
    guard: &Guard,
    pid: u32,
    ok: impl Fn(&str) -> bool,
) -> Res<String> {
    let t = Instant::now();
    loop {
        alive(guard, pid)?;
        if let Ok(text) = scrape_metrics().await
            && ok(&text)
        {
            return Ok(text);
        }
        if t.elapsed() > deadline {
            return Err(format!("{what}: not within {deadline:?}"));
        }
        sleep(DUMP_PROBE_GAP).await;
    }
}

/// Joins every task in `set`, collecting records; the first failure aborts
/// the rest and is returned.
async fn join_changes(
    set: &mut tokio::task::JoinSet<Res<Vec<ChangeRecord>>>,
    out: &mut Vec<ChangeRecord>,
) -> Res<()> {
    while let Some(r) = set.join_next().await {
        match r {
            Ok(Ok(v)) => out.extend(v),
            Ok(Err(e)) => {
                set.abort_all();
                return Err(e);
            }
            Err(e) => {
                set.abort_all();
                return Err(format!("change task: {e}"));
            }
        }
    }
    Ok(())
}

/// The change-during-dump phase; see the section comment. Every change must
/// be seen at every receiver within `--timeout-secs`, every session must hold
/// from its first Established reading until the receiver is back to exactly N,
/// and at least one change must land mid-dump.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn change_during_dump(
    args: &Args,
    dut: &mut DutHandle,
    mon: &Monitor,
    guard: &Guard,
    pid: u32,
    n: u64,
    dir: &Path,
    m: &mut RunMetrics,
    detail: &mut RunDetail,
) -> Res<()> {
    // `GoBGP` has no End-of-RIB metric: its dump ends, for classifying
    // changes, when the receiver's imported count first reaches N (read by
    // the monitor, every `POLL`). See `receiver_probes`.
    let client = match dut {
        DutHandle::Ironbgpd { client, .. } => ChangeApi::Ironbgpd(client.clone()),
        DutHandle::Gobgp { client, .. } => ChangeApi::Gobgp(client.clone()),
    };
    let daemon_eor = matches!(client, ChangeApi::Ironbgpd(_));
    let deadline = Duration::from_secs(args.timeout_secs);
    let interval = Duration::from_millis(args.change_interval_ms);
    let mut clis = Vec::new();
    for i in all_receivers() {
        clis.push(BirdCli::connect(i).await?);
    }
    let mut window = LockHists::new();
    let mut records: Vec<ChangeRecord> = Vec::new();
    let mut probe_log = String::from("dump\tsecs\tdone_secs\teor\n");
    let mut teardown_log = String::from("dump\tprefix\tsecs_after_disable\tapi_ms\n");
    let mut teardown_api: Vec<f64> = Vec::new();
    let mut k = 0_u32;
    let mut ghost = args.change_ghost;
    let mut reset = args.change_reset;
    for dump in 1..=args.change_dumps {
        // Every receiver drops its session and empties.
        let t_off = Instant::now();
        for (i, c) in clis.iter_mut().enumerate() {
            c.cmd("disable dut")
                .await
                .map_err(|e| format!("receiver {i}: disable: {e}"))?;
        }
        // Blocks made while the daemon tears the sessions down: how long
        // the call takes (the session is down, so nothing reaches a peer).
        let tear = {
            let mut api = client.clone();
            let count = args.teardown_changes;
            tokio::spawn(async move {
                let mut out = Vec::new();
                for j in 0..count {
                    let prefix = teardown_prefix(dump, j);
                    let start = Instant::now();
                    api.block(prefix, deadline).await?;
                    out.push((
                        prefix,
                        start.saturating_duration_since(t_off),
                        start.elapsed(),
                    ));
                    sleep(interval).await;
                }
                Ok::<_, String>(out)
            })
        };
        wait_receivers_empty(mon, t_off, deadline).await?;
        let before = if daemon_eor {
            wait_metrics(
                "every session down at the daemon",
                deadline,
                guard,
                pid,
                |t| sessions_up(t).iter().all(|u| !u),
            )
            .await?
        } else {
            // The receiver has closed the session; give the DUT a moment to
            // see it before reconnecting.
            sleep(Duration::from_secs(1)).await;
            String::new()
        };
        // Each call is bounded; so is the wait for the task, which is
        // aborted if the daemon stops answering.
        let tear = join_within(deadline, "teardown blocks", tear).await?;
        for (prefix, after, took) in &tear {
            client.clone().unblock(*prefix, deadline).await?;
            let _ = writeln!(
                teardown_log,
                "{dump}\t{prefix}/{}\t{:.4}\t{:.3}",
                host_len(),
                secs(*after),
                ms(*took)
            );
            teardown_api.push(ms(*took));
        }
        let _ = std::fs::write(dir.join("teardown.tsv"), &teardown_log);
        let eor_base = eor_counts(&before);

        let stop = Arc::new(AtomicBool::new(false));
        let watches: Vec<Arc<RouteWatch>> =
            all_receivers().iter().map(|_| Arc::default()).collect();
        let observers: Vec<_> = all_receivers()
            .into_iter()
            .map(|i| tokio::spawn(watch_routes(i, Arc::clone(&watches[i]), Arc::clone(&stop))))
            .collect();
        let dump_probes = Arc::new(Mutex::new(Vec::new()));
        let prober = tokio::spawn(probe_dump(
            eor_base,
            Arc::clone(&dump_probes),
            Arc::clone(&stop),
            daemon_eor,
        ));
        // Set once the dump starts, for the receiver-side End-of-RIB.
        let mut t_dump: Option<Instant> = None;
        let first_record = records.len();

        let phase = async {
            // A fresh session at every receiver: a full table dump.
            let t_on = Instant::now();
            t_dump = Some(t_on);
            detail.sessions.open(
                format!("change-during-dump #{dump}"),
                &all_receivers(),
                t_on,
            );
            for (i, c) in clis.iter_mut().enumerate() {
                c.cmd("enable dut")
                    .await
                    .map_err(|e| format!("receiver {i}: enable: {e}"))?;
            }
            while !watches.iter().all(|w| w.established().is_some()) {
                alive(guard, pid)?;
                if let Some(e) = watches.iter().find_map(|w| w.failed()) {
                    return Err(e);
                }
                if t_on.elapsed() > deadline {
                    return Err(format!("sessions not Established within {deadline:?}"));
                }
                sleep(PROBE_GAP).await;
            }
            // Changes on a cadence while the dump runs.
            let sem = Arc::new(tokio::sync::Semaphore::new(args.change_concurrency.max(1)));
            let mut set = tokio::task::JoinSet::new();
            let mut started = 0_u32;
            let mut spawn = |set: &mut tokio::task::JoinSet<_>,
                             permit: tokio::sync::OwnedSemaphorePermit,
                             ghost: bool| {
                let fut = change_pair(
                    client.clone(),
                    watches.clone(),
                    (dump, t_on),
                    change_prefix(k),
                    deadline,
                    ghost,
                );
                k += 1;
                set.spawn(async move {
                    let r = fut.await;
                    drop(permit);
                    r
                });
            };
            let ended = || {
                if !daemon_eor {
                    *dump_probes.lock().expect("lock") = receiver_probes(mon, t_on, n);
                }
                dump_ended(&dump_probes)
            };
            loop {
                let permit = Arc::clone(&sem).acquire_owned().await.expect("open");
                if ended() || started >= args.change_max {
                    break;
                }
                alive(guard, pid)?;
                spawn(&mut set, permit, std::mem::take(&mut ghost));
                started += 1;
                if std::mem::take(&mut reset) {
                    clis[0].cmd("restart dut").await?;
                }
                sleep(interval).await;
            }
            while !ended() {
                alive(guard, pid)?;
                if t_on.elapsed() > deadline {
                    return Err(format!("End-of-RIB not sent within {deadline:?}"));
                }
                sleep(PROBE_GAP).await;
            }
            join_changes(&mut set, &mut records).await?;
            // Every receiver holds exactly N again, on the session it got.
            let t_full = Instant::now();
            let reached = wait_receivers(
                mon,
                guard,
                &all_receivers(),
                n,
                t_full,
                deadline,
                None,
                false,
                pid,
            )
            .await?;
            for (i, r) in reached.iter().enumerate() {
                let to = r.full_done.expect("full");
                loop {
                    match judge_session_held(i, &mon.since(i, t_on), t_on, to) {
                        Verdict::Done(()) => break,
                        Verdict::Failed(e) => return Err(e),
                        Verdict::Pending if to.elapsed() > OBSERVER_GRACE => {
                            return Err(format!(
                                "receiver {i}: no reading within {OBSERVER_GRACE:?} after it \
                                 was full (observer stalled)"
                            ));
                        }
                        Verdict::Pending => sleep(POLL).await,
                    }
                }
            }
            // The lock window ends before the after-dump controls.
            let after = if daemon_eor {
                scrape_metrics().await?
            } else {
                String::new()
            };
            for ((metric, kind), h) in lock_diff(&before, &after) {
                let e = window.entry((metric, kind)).or_default();
                *e = hist_add(e, &h);
            }
            let (s, s0) = (parse_prom(&after), parse_prom(&before));
            for i in all_receivers() {
                let peer = receiver_addr(i).to_string();
                let sum = |s: &[PromSample]| {
                    prom_value(
                        s,
                        "ironbgpd_bgp_initial_export_seconds_sum",
                        &[("peer", &peer), ("afi", afi_label())],
                    )
                    .unwrap_or(0.0)
                };
                m.insert(
                    format!("change.dump{dump}.r{i}.daemon_dump_secs"),
                    sum(&s) - sum(&s0),
                );
            }
            // Controls: the same changes once the dump is over.
            for _ in 0..args.change_after {
                let permit = Arc::clone(&sem).acquire_owned().await.expect("open");
                alive(guard, pid)?;
                spawn(&mut set, permit, false);
                sleep(interval).await;
            }
            join_changes(&mut set, &mut records).await?;
            Ok::<_, String>(())
        }
        .await;
        stop.store(true, Ordering::Relaxed);
        for o in observers {
            let _ = o.await;
        }
        let _ = prober.await;
        if !daemon_eor && let Some(t_on) = t_dump {
            *dump_probes.lock().expect("lock") = receiver_probes(mon, t_on, n);
        }
        let probes = dump_probes.lock().expect("lock").clone();
        if let Some(t0) = probes.first().map(|p| p.at) {
            for p in &probes {
                let _ = writeln!(
                    probe_log,
                    "{dump}\t{:.4}\t{:.4}\t{:?}",
                    secs(p.at - t0),
                    secs(p.done - t0),
                    p.eor
                );
            }
        }
        let up: Vec<Option<Instant>> = watches.iter().map(|w| w.established()).collect();
        for r in &mut records[first_record..] {
            r.class = classify(&probes, &up, r.start);
        }
        let read = detail.sessions.read(&all_receivers()).await;
        detail.sessions.classify(&mut records[first_record..], 0);
        let _ = std::fs::write(dir.join("dump-probes.tsv"), &probe_log);
        write_changes(dir, &records);
        phase?;
        read?;
        // The next dump's `disable dut` ends the sessions.
        detail.sessions.close();
        let count = |c| {
            records[first_record..]
                .iter()
                .filter(|r| r.class == c)
                .count()
        };
        println!(
            "  change-during-dump #{dump}: {} changes mid-dump, {} after, {} at the boundary, \
             {} during an outage",
            count(DumpClass::Mid),
            count(DumpClass::After),
            count(DumpClass::Boundary),
            count(DumpClass::Outage)
        );
    }
    #[allow(clippy::cast_precision_loss)]
    for c in [
        DumpClass::Mid,
        DumpClass::After,
        DumpClass::Boundary,
        DumpClass::Outage,
    ] {
        let v = records.iter().filter(|r| r.class == c).count();
        m.insert(format!("change.{}.count", c.name()), v as f64);
    }
    for (q, name) in [(0.5, "p50"), (0.99, "p99"), (1.0, "max")] {
        if let Some(v) = quantile(&mut teardown_api, q) {
            m.insert(format!("change.teardown_api_{name}_ms"), v);
        }
    }
    if !teardown_api.is_empty() {
        println!(
            "  blocks during teardown: {} calls, p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
            teardown_api.len(),
            quantile(&mut teardown_api, 0.5).unwrap_or(f64::NAN),
            quantile(&mut teardown_api, 0.99).unwrap_or(f64::NAN),
            quantile(&mut teardown_api, 1.0).unwrap_or(f64::NAN)
        );
    }
    record_lock_summary(m, "change", &window);
    detail.locks.push(("change-during-dump".into(), window));
    let mid = records.iter().filter(|r| r.class == DumpClass::Mid).count();
    detail.changes.extend(records);
    if mid == 0 {
        return Err("no change landed mid-dump (see dump-probes.tsv)".into());
    }
    Ok(())
}

fn write_changes(dir: &Path, records: &[ChangeRecord]) {
    // Wall-clock call start, to match receiver-side captures (tcpdump).
    let (now, wall) = (Instant::now(), std::time::SystemTime::now());
    let unix = |t: Instant| {
        wall.checked_sub(now.saturating_duration_since(t))
            .and_then(|w| w.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64())
    };
    let mut out = String::from("dump\tprefix\top\tclass\tsecs_after_enable\tapi_ms");
    for i in all_receivers() {
        let _ = write!(out, "\tvis_r{i}_ms\tres_r{i}_ms");
    }
    out.push_str("\tstart_unix\n");
    for r in records {
        let _ = write!(
            out,
            "{}\t{}/{}\t{}\t{}\t{:.4}\t{:.3}",
            r.dump,
            r.prefix,
            host_len(),
            if r.block { "block" } else { "unblock" },
            r.class.name(),
            secs(r.after_enable),
            ms(r.api)
        );
        for (v, s) in r.vis.iter().zip(&r.res) {
            let _ = write!(out, "\t{:.3}\t{:.3}", ms(*v), ms(*s));
        }
        let _ = write!(out, "\t{:.6}", unix(r.start));
        out.push('\n');
    }
    let _ = std::fs::write(dir.join("changes.tsv"), out);
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Nearest-rank quantile of `v` (sorted in place); `None` if empty.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn quantile(v: &mut [f64], q: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let rank = ((q * v.len() as f64) - 1e-9).ceil().max(1.0) as usize;
    Some(v[rank.min(v.len()) - 1])
}

// ── Prometheus text ──────────────────────────────────────────────────────────

/// One sample line of the Prometheus text format.
#[derive(Clone, Debug, PartialEq)]
struct PromSample {
    name: String,
    labels: BTreeMap<String, String>,
    value: f64,
}

fn parse_prom_f64(s: &str) -> Option<f64> {
    match s {
        "+Inf" | "Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        "NaN" => Some(f64::NAN),
        _ => s.parse().ok(),
    }
}

/// Parses the sample lines of a scrape; other lines (HTTP headers, comments)
/// are skipped.
fn parse_prom(text: &str) -> Vec<PromSample> {
    text.lines().filter_map(parse_prom_line).collect()
}

fn parse_prom_line(l: &str) -> Option<PromSample> {
    let l = l.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let name_end = l.find(['{', ' '])?;
    let name = &l[..name_end];
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    {
        return None;
    }
    let mut labels = BTreeMap::new();
    let mut rest = &l[name_end..];
    if let Some(mut r) = rest.strip_prefix('{') {
        loop {
            r = r.trim_start_matches([',', ' ']);
            if let Some(after) = r.strip_prefix('}') {
                rest = after;
                break;
            }
            let eq = r.find('=')?;
            let key = r[..eq].trim().to_string();
            let quoted = r[eq + 1..].strip_prefix('"')?;
            let mut value = String::new();
            let mut it = quoted.char_indices();
            let end = loop {
                let (j, c) = it.next()?;
                match c {
                    '\\' => {
                        let (_, e) = it.next()?;
                        value.push(if e == 'n' { '\n' } else { e });
                    }
                    '"' => break j,
                    c => value.push(c),
                }
            };
            labels.insert(key, value);
            r = &quoted[end + 1..];
        }
    }
    let value = parse_prom_f64(rest.split_whitespace().next()?)?;
    Some(PromSample {
        name: name.to_string(),
        labels,
        value,
    })
}

/// The first sample named `name` carrying every label in `want`.
fn prom_value(samples: &[PromSample], name: &str, want: &[(&str, &str)]) -> Option<f64> {
    samples
        .iter()
        .find(|s| {
            s.name == name
                && want
                    .iter()
                    .all(|(k, v)| s.labels.get(*k).map(String::as_str) == Some(*v))
        })
        .map(|s| s.value)
}

/// A Prometheus histogram: cumulative counts by upper bound (`le`), sorted.
#[derive(Clone, Debug, Default, PartialEq)]
struct Hist {
    buckets: Vec<(f64, f64)>,
    sum: f64,
    count: f64,
}

impl Hist {
    /// The cumulative count at `le`: that of the largest bound not above it.
    fn cum_at(&self, le: f64) -> f64 {
        self.buckets
            .iter()
            .take_while(|(b, _)| *b <= le)
            .last()
            .map_or(0.0, |(_, c)| *c)
    }

    /// The smallest bucket bound holding at least a `q` share of the
    /// observations (nearest rank); `None` without observations. `q = 1`
    /// gives the bound of the largest observation.
    fn bound(&self, q: f64) -> Option<f64> {
        if self.count <= 0.0 {
            return None;
        }
        let need = ((q * self.count) - 1e-9).ceil().max(1.0);
        Some(
            self.buckets
                .iter()
                .find(|(_, c)| *c >= need)
                .map_or(f64::INFINITY, |(le, _)| *le),
        )
    }
}

/// Every series of histogram `name`, by its `kind` label.
fn histograms(samples: &[PromSample], name: &str) -> BTreeMap<String, Hist> {
    let (bucket, sum, count) = (
        format!("{name}_bucket"),
        format!("{name}_sum"),
        format!("{name}_count"),
    );
    let mut out: BTreeMap<String, Hist> = BTreeMap::new();
    for s in samples {
        let Some(kind) = s.labels.get("kind") else {
            continue;
        };
        if s.name == bucket {
            if let Some(le) = s.labels.get("le").and_then(|v| parse_prom_f64(v)) {
                out.entry(kind.clone())
                    .or_default()
                    .buckets
                    .push((le, s.value));
            }
        } else if s.name == sum {
            out.entry(kind.clone()).or_default().sum = s.value;
        } else if s.name == count {
            out.entry(kind.clone()).or_default().count = s.value;
        }
    }
    for h in out.values_mut() {
        h.buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    out
}

/// `after` minus `before`: the observations made between two scrapes.
fn hist_sub(after: &Hist, before: Option<&Hist>) -> Hist {
    let Some(b) = before else {
        return after.clone();
    };
    Hist {
        buckets: after
            .buckets
            .iter()
            .map(|&(le, c)| (le, c - b.cum_at(le)))
            .collect(),
        sum: after.sum - b.sum,
        count: after.count - b.count,
    }
}

/// The observations of both, over the union of their bucket bounds.
fn hist_add(a: &Hist, b: &Hist) -> Hist {
    let mut les: Vec<f64> = a.buckets.iter().chain(&b.buckets).map(|x| x.0).collect();
    les.sort_by(f64::total_cmp);
    les.dedup();
    Hist {
        buckets: les
            .into_iter()
            .map(|le| (le, a.cum_at(le) + b.cum_at(le)))
            .collect(),
        sum: a.sum + b.sum,
        count: a.count + b.count,
    }
}

const LOCK_HOLD: &str = "ironbgpd_state_lock_hold_seconds";
const LOCK_WAIT: &str = "ironbgpd_state_lock_wait_seconds";

/// Lock histograms observed in a window, by (`hold` or `wait`, kind).
type LockHists = BTreeMap<(String, String), Hist>;

/// The lock holds and waits observed between two scrapes, per kind (kinds
/// with none left out).
fn lock_diff(before: &str, after: &str) -> LockHists {
    let (b, a) = (parse_prom(before), parse_prom(after));
    let mut out = LockHists::new();
    for (label, name) in [("hold", LOCK_HOLD), ("wait", LOCK_WAIT)] {
        let hb = histograms(&b, name);
        for (kind, h) in histograms(&a, name) {
            let d = hist_sub(&h, hb.get(&kind));
            if d.count > 0.0 {
                out.insert((label.to_string(), kind), d);
            }
        }
    }
    out
}

/// The merged histogram of `metric` over the kinds `keep` accepts.
fn lock_merged(h: &LockHists, metric: &str, keep: impl Fn(&str) -> bool) -> Hist {
    h.iter()
        .filter(|((m, k), _)| m == metric && keep(k))
        .fold(Hist::default(), |acc, (_, x)| hist_add(&acc, x))
}

/// Run metrics for a lock window: hold p99 and max over every kind; wait p99
/// and max over the `grpc_` kinds (bucket upper bounds, seconds).
fn record_lock_summary(m: &mut RunMetrics, window: &str, h: &LockHists) {
    let hold = lock_merged(h, "hold", |_| true);
    let wait = lock_merged(h, "wait", |k| k.starts_with("grpc_"));
    for (key, v) in [
        ("hold_p99_s", hold.bound(0.99)),
        ("hold_max_s", hold.bound(1.0)),
        ("grpc_wait_p99_s", wait.bound(0.99)),
        ("grpc_wait_max_s", wait.bound(1.0)),
    ] {
        if let Some(v) = v {
            m.insert(format!("locks.{window}.{key}"), v);
        }
    }
}

/// A scrape for a lock window, or `None` for a daemon without the metrics.
async fn lock_scrape(dut: &DutHandle) -> Option<String> {
    match dut {
        DutHandle::Ironbgpd { .. } => scrape_metrics().await.ok(),
        DutHandle::Gobgp { .. } => None,
    }
}

/// Run detail beyond the per-run metrics: kept whole for the report.
#[derive(Default)]
struct RunDetail {
    changes: Vec<ChangeRecord>,
    /// Lock histograms per window (`advertise`, `change-during-dump`).
    locks: Vec<(String, LockHists)>,
    /// The receivers' sessions, and the spans in which they must hold.
    sessions: sessions::SessionLog,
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
    let _ = std::fs::remove_dir_all(cli_root());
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
         kernel {kernel}; OS {os}; Docker {docker}; GoBGP image {}; BIRD image {}; \
         address family {}.",
        args.gobgp_image,
        args.bird_image,
        args.family.label(),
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
    let family = args.family.label();
    let mut s = String::new();
    let _ = writeln!(s, "# capacity results\n");
    let _ = writeln!(s, "{context}\n");
    let _ = writeln!(
        s,
        "Address family: {family}. CPU: {power}. Receivers: {} x BIRD ({}), extended messages {}. Batch {}. Sessions first: {}.\n",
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
            let _ = writeln!(
                s,
                "- {} {family} {} run {}: {e}",
                o.dut.name(),
                o.scale,
                o.run
            );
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
        "| daemon | family | scale | metric | median | range | n |\n|---|---|---|---|---|---|---|"
    );
    for ((d, sc, k), mut v) in keys {
        let (med, lo, hi) = median_range(&mut v);
        let _ = writeln!(
            s,
            "| {d} | {family} | {sc} | {k} | {med:.2} | {lo:.2}–{hi:.2} | {} |",
            v.len()
        );
    }
    render_changes(&mut s, outcomes);
    render_locks(&mut s, outcomes);
    render_csv(&mut s, outcomes, args.family);
    let _ = writeln!(
        s,
        "\n## Raw (daemon, family, scale, run, metric, value)\n\n```"
    );
    for o in outcomes {
        for (k, v) in &o.metrics {
            let _ = writeln!(
                s,
                "{}\t{family}\t{}\t{}\t{k}\t{v:.4}",
                o.dut.name(),
                o.scale,
                o.run
            );
        }
    }
    let _ = writeln!(s, "```");
    s
}

/// Outcomes grouped by daemon and scale, in run order.
fn by_point(outcomes: &[RunOutcome]) -> Vec<((Dut, u32), Vec<&RunOutcome>)> {
    let mut out: Vec<((Dut, u32), Vec<&RunOutcome>)> = Vec::new();
    for o in outcomes {
        match out.iter_mut().find(|(k, _)| *k == (o.dut, o.scale)) {
            Some((_, v)) => v.push(o),
            None => out.push(((o.dut, o.scale), vec![o])),
        }
    }
    out
}

/// `p50 / p99 / max` of `v`, in milliseconds.
fn pct3(mut v: Vec<f64>) -> String {
    let fmt = |x: Option<f64>| x.map_or_else(|| "–".to_string(), |x| format!("{x:.1}"));
    let (p50, p99, max) = (
        quantile(&mut v, 0.5),
        quantile(&mut v, 0.99),
        quantile(&mut v, 1.0),
    );
    format!("{} / {} / {}", fmt(p50), fmt(p99), fmt(max))
}

/// The change-during-dump table: every change of every run of a point,
/// pooled, split by whether the dump was running when it was made.
fn render_changes(s: &mut String, outcomes: &[RunOutcome]) {
    if outcomes.iter().all(|o| o.detail.changes.is_empty()) {
        return;
    }
    let nrx = outcomes
        .iter()
        .flat_map(|o| &o.detail.changes)
        .map(|c| c.vis.len())
        .max()
        .unwrap_or(0);
    let _ = writeln!(
        s,
        "\n## Changes during a dump (ms, p50 / p99 / max, pooled over runs)\n\n\
         API: call start to response. Visible at rI: call start until a reading of \
         receiver I that shows the change returned; resolution: the most that reading \
         can be late. Mid-dump: some receiver Established and not yet sent End-of-RIB \
         when the call started; after-dump: every End-of-RIB sent; boundary: neither shown; outage: a \
         receiver had no session while the change was under way.\n"
    );
    let mut head = String::from("| daemon | scale | class | op | n | API |");
    let mut rule = String::from("|---|---|---|---|---|---|");
    for i in 0..nrx {
        let _ = write!(head, " visible at r{i} |");
        rule.push_str("---|");
    }
    head.push_str(" worst resolution |");
    rule.push_str("---|");
    let _ = writeln!(s, "{head}\n{rule}");
    for ((dut, scale), os) in by_point(outcomes) {
        let all: Vec<&ChangeRecord> = os.iter().flat_map(|o| &o.detail.changes).collect();
        if all.is_empty() {
            continue;
        }
        for (class, op) in [
            (DumpClass::Mid, None),
            (DumpClass::Mid, Some(true)),
            (DumpClass::Mid, Some(false)),
            (DumpClass::After, None),
            (DumpClass::Boundary, None),
            (DumpClass::Outage, None),
        ] {
            let v: Vec<&&ChangeRecord> = all
                .iter()
                .filter(|c| c.class == class && op.is_none_or(|b| c.block == b))
                .collect();
            let mut row = format!(
                "| {} | {scale} | {} | {} | {} | {} |",
                dut.name(),
                class.name(),
                op.map_or("all", |b| if b { "block" } else { "unblock" }),
                v.len(),
                pct3(v.iter().map(|c| ms(c.api)).collect())
            );
            for i in 0..nrx {
                let _ = write!(
                    row,
                    " {} |",
                    pct3(
                        v.iter()
                            .filter_map(|c| c.vis.get(i))
                            .map(|d| ms(*d))
                            .collect()
                    )
                );
            }
            let worst = v
                .iter()
                .flat_map(|c| &c.res)
                .map(|d| ms(*d))
                .fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.max(x))));
            let _ = write!(
                row,
                " {} |",
                worst.map_or_else(|| "–".to_string(), |w| format!("{w:.1}"))
            );
            let _ = writeln!(s, "{row}");
        }
    }
}

fn fmt_le(v: Option<f64>) -> String {
    match v {
        None => "–".into(),
        Some(x) if x.is_infinite() => "+Inf".into(),
        Some(x) => format!("≤ {x}"),
    }
}

/// Per run and window, each lock kind's holds and waits (bucket bounds, s).
fn render_locks(s: &mut String, outcomes: &[RunOutcome]) {
    if outcomes.iter().all(|o| o.detail.locks.is_empty()) {
        return;
    }
    let _ = writeln!(
        s,
        "\n## State lock (seconds; p50, p99 and max are histogram bucket upper bounds)\n\n\
         Each window is the difference of two `/metrics` scrapes: advertise from just \
         before the receivers start until every receiver is full; change-during-dump \
         from every session down until every receiver is full again, summed over its \
         dumps (the after-dump controls excluded).\n\n\
         | daemon | scale | run | window | metric | kind | count | sum | p50 | p99 | max |\n\
         |---|---|---|---|---|---|---|---|---|---|---|"
    );
    for o in outcomes {
        for (window, h) in &o.detail.locks {
            for ((metric, kind), x) in h {
                let _ = writeln!(
                    s,
                    "| {} | {} | {} | {window} | {metric} | {kind} | {} | {:.4} | {} | {} | {} |",
                    o.dut.name(),
                    o.scale,
                    o.run,
                    x.count,
                    x.sum,
                    fmt_le(x.bound(0.5)),
                    fmt_le(x.bound(0.99)),
                    fmt_le(x.bound(1.0)),
                );
            }
        }
    }
}

/// The values for the change, lock and family columns of
/// `results/capacity.csv`, in its column order, per daemon and scale. A row
/// is identified by `tool`, `routes` and `family`.
fn render_csv(s: &mut String, outcomes: &[RunOutcome], family: Afi) {
    let _ = writeln!(
        s,
        "\n## CSV fields (change, lock and family columns of results/capacity.csv)\n\n```\n\
         tool,routes,chg_mid_count,chg_after_count,chg_api_p50_ms,chg_api_p99_ms,\
         chg_api_max_ms,chg_vis_p50_ms,chg_vis_p99_ms,chg_vis_max_ms,\
         chg_vis_resolution_max_ms,chg_after_api_p50_ms,chg_after_vis_p50_ms,\
         lock_hold_p99_s,lock_hold_max_s,chg_lock_hold_max_s,chg_grpc_wait_p99_s,\
         chg_grpc_wait_max_s,family"
    );
    for ((dut, scale), os) in by_point(outcomes) {
        let all: Vec<&ChangeRecord> = os.iter().flat_map(|o| &o.detail.changes).collect();
        let class = |c| all.iter().filter(move |r| r.class == c);
        let f = |x: Option<f64>, p: usize| x.map_or_else(String::new, |x| format!("{x:.p$}"));
        let api: Vec<f64> = class(DumpClass::Mid).map(|c| ms(c.api)).collect();
        let vis: Vec<f64> = class(DumpClass::Mid)
            .flat_map(|c| c.vis.iter().map(|d| ms(*d)))
            .collect();
        let res = class(DumpClass::Mid)
            .flat_map(|c| c.res.iter().map(|d| ms(*d)))
            .fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.max(x))));
        let mut after_api: Vec<f64> = class(DumpClass::After).map(|c| ms(c.api)).collect();
        let mut after_vis: Vec<f64> = class(DumpClass::After)
            .flat_map(|c| c.vis.iter().map(|d| ms(*d)))
            .collect();
        let q = |v: &[f64], x| quantile(&mut v.to_vec(), x);
        let med = |key: &str| {
            let mut v: Vec<f64> = os
                .iter()
                .filter_map(|o| o.metrics.get(key).copied())
                .collect();
            if v.is_empty() {
                None
            } else {
                Some(median_range(&mut v).0)
            }
        };
        let cols = [
            if all.is_empty() {
                String::new()
            } else {
                class(DumpClass::Mid).count().to_string()
            },
            if all.is_empty() {
                String::new()
            } else {
                class(DumpClass::After).count().to_string()
            },
            f(q(&api, 0.5), 1),
            f(q(&api, 0.99), 1),
            f(q(&api, 1.0), 1),
            f(q(&vis, 0.5), 1),
            f(q(&vis, 0.99), 1),
            f(q(&vis, 1.0), 1),
            f(res, 1),
            f(quantile(&mut after_api, 0.5), 1),
            f(quantile(&mut after_vis, 0.5), 1),
            f(med("locks.advertise.hold_p99_s"), 4),
            f(med("locks.advertise.hold_max_s"), 4),
            f(med("locks.change.hold_max_s"), 4),
            f(med("locks.change.grpc_wait_p99_s"), 4),
            f(med("locks.change.grpc_wait_max_s"), 4),
        ];
        let _ = writeln!(
            s,
            "{},{scale},{},{}",
            dut.name(),
            cols.join(","),
            family.label()
        );
    }
    let _ = writeln!(s, "```");
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args = Args::parse();
    RECEIVER_COUNT.store(usize::from(args.receivers), Ordering::Relaxed);
    if args.receiver_delay_ms.is_some() && args.receiver_network == "host" {
        eprintln!("--receiver-delay-ms needs a --receiver-network other than host");
        return std::process::ExitCode::FAILURE;
    }
    let _ = DUT_ADDR.set(args.dut_address);
    let _ = AFI.set(args.family);
    if args.family == Afi::Ipv6 && args.daemons.contains(&Dut::Gobgp) {
        eprintln!("--family ipv6 is supported for ironbgpd only");
        return std::process::ExitCode::FAILURE;
    }
    let _ = RECEIVER_BASE.set(args.receiver_base);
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
                let family = args.family.label();
                let _ = std::fs::write(
                    dir.join("run.txt"),
                    format!(
                        "daemon {}\nfamily {family}\nscale {scale}\nrun {run}\n",
                        dut.name()
                    ),
                );
                println!("━━ {} {family} {scale} run {run}", dut.name());
                guard.tripped.store(false, Ordering::Relaxed);
                guard.min_avail_kib.store(u32::MAX, Ordering::Relaxed);
                let mut metrics = RunMetrics::new();
                let mut detail = RunDetail::default();
                let mut slot = None;
                let res = one_run(
                    &args,
                    dut,
                    scale,
                    &dir,
                    &guard,
                    &mut metrics,
                    &mut detail,
                    &mut slot,
                )
                .await;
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
                let res = sessions::judge_run(res, &mut detail.sessions).await;
                cleanup_all(&dir, slot).await;
                if let Err(e) = &res {
                    println!("  FAILED: {e}");
                }
                outcomes.push(RunOutcome {
                    dut,
                    scale,
                    run,
                    metrics,
                    detail,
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

    // ── Changes during a dump ───────────────────────────────────────────────
    //
    // Expected outcomes follow from what the probes show: a change counts as
    // seen at the first probe showing it, its latency runs to when that probe
    // returned, and it is only as precise as the span since the last probe
    // that did not show it was launched.

    fn probe(t0: Instant, at_ms: u64, done_ms: u64, present: bool) -> Probe {
        Probe {
            at: at(t0, at_ms),
            done: at(t0, done_ms),
            present,
        }
    }

    const DL: Duration = Duration::from_secs(1);

    #[test]
    fn a_block_is_seen_at_the_return_of_the_first_probe_showing_it() {
        let t0 = Instant::now();
        // Call at 100 ms; absent at 98–99, 102–103; present at 105–106.
        let p = [
            probe(t0, 98, 99, false),
            probe(t0, 102, 103, false),
            probe(t0, 105, 106, true),
        ];
        let v = judge_change(&p, at(t0, 100), true, DL);
        assert_eq!(
            v,
            Verdict::Done(Seen {
                at: at(t0, 105),
                done: at(t0, 106),
                resolution: Duration::from_millis(4),
            })
        );
    }

    #[test]
    fn a_change_shown_by_the_first_probe_is_only_bounded_by_the_call() {
        let t0 = Instant::now();
        let v = judge_change(&[probe(t0, 90, 130, true)], at(t0, 100), true, DL);
        let Verdict::Done(s) = v else { panic!("{v:?}") };
        assert_eq!(s.resolution, Duration::from_millis(30));
    }

    #[test]
    fn a_change_shown_before_its_call_fails() {
        let t0 = Instant::now();
        // A block already present before it was sent (a stale prefix), or an
        // unblock already absent before it was sent (a lost route).
        for want in [true, false] {
            let p = [probe(t0, 10, 20, want), probe(t0, 110, 120, want)];
            assert!(failed(&judge_change(&p, at(t0, 100), want, DL)), "{want}");
        }
    }

    #[test]
    fn a_change_never_seen_fails_once_a_probe_passes_the_deadline() {
        let t0 = Instant::now();
        let mut p: Vec<Probe> = (0..10)
            .map(|k| probe(t0, 100 + k * 100, 101 + k * 100, false))
            .collect();
        assert_eq!(judge_change(&p, at(t0, 50), true, DL), Verdict::Pending);
        p.push(probe(t0, 1100, 1101, false));
        assert!(failed(&judge_change(&p, at(t0, 50), true, DL)));
    }

    #[test]
    fn a_change_first_seen_in_a_probe_returning_after_the_deadline_fails() {
        let t0 = Instant::now();
        // Launched in time, returned 1.05 s after the call.
        let p = [probe(t0, 0, 10, false), probe(t0, 900, 1050, true)];
        assert!(failed(&judge_change(&p, at(t0, 0), true, DL)));
    }

    fn dprobe(t0: Instant, at_ms: u64, done_ms: u64, eor: bool) -> DumpProbe {
        DumpProbe {
            at: at(t0, at_ms),
            done: at(t0, done_ms),
            eor: vec![eor, eor],
        }
    }

    #[test]
    fn a_change_is_mid_dump_only_between_session_up_and_end_of_rib() {
        let t0 = Instant::now();
        // Both receivers showed Established by 10 ms.
        let up = [Some(at(t0, 8)), Some(at(t0, 10))];
        let p = [
            dprobe(t0, 0, 2, false),
            dprobe(t0, 20, 22, false),
            dprobe(t0, 30, 32, true),
        ];
        assert_eq!(classify(&p, &up, at(t0, 15)), DumpClass::Mid);
        // One receiver Established and dumping is enough.
        assert_eq!(classify(&p, &up, at(t0, 9)), DumpClass::Mid);
        assert_eq!(
            classify(&p, &[Some(at(t0, 8)), None], at(t0, 15)),
            DumpClass::Mid
        );
        // No receiver shown Established before the call.
        assert_eq!(classify(&p, &up, at(t0, 7)), DumpClass::Boundary);
        assert_eq!(classify(&p, &[None, None], at(t0, 15)), DumpClass::Boundary);
        // The dump ended between the last scrape showing it running and the
        // first showing it over: not provably either.
        assert_eq!(classify(&p, &up, at(t0, 25)), DumpClass::Boundary);
        assert_eq!(classify(&p, &up, at(t0, 40)), DumpClass::After);
        // A scrape launched before the call may have read the state before
        // it, so it cannot show the dump still running at the call.
        let straddle = [dprobe(t0, 12, 30, false)];
        assert_eq!(classify(&straddle, &up, at(t0, 25)), DumpClass::Boundary);
        // Receiver 0 done, receiver 1 still dumping: mid-dump.
        let mixed = [
            DumpProbe {
                at: at(t0, 20),
                done: at(t0, 22),
                eor: vec![true, false],
            },
            dprobe(t0, 40, 42, true),
        ];
        assert_eq!(classify(&mixed, &up, at(t0, 15)), DumpClass::Mid);
        // Only receiver 1 still dumping, but not Established before the call.
        assert_eq!(
            classify(&mixed, &[Some(at(t0, 8)), Some(at(t0, 16))], at(t0, 15)),
            DumpClass::Boundary
        );
        // Between the two End-of-RIBs with no scrape after the call showing
        // receiver 1's dump running: boundary, not after-dump.
        assert_eq!(classify(&mixed, &up, at(t0, 30)), DumpClass::Boundary);
    }

    #[test]
    fn a_session_must_hold_from_its_first_established_reading() {
        let t0 = Instant::now();
        let mut r = vec![down(t0, 0, "Active")];
        r.extend(every(200, 2000, |ms| up(t0, ms, "t1", 0)));
        assert_eq!(
            judge_session_held(0, &r, t0, at(t0, 1500)),
            Verdict::Done(())
        );
        assert_eq!(
            judge_session_held(0, &r, t0, at(t0, 2500)),
            Verdict::Pending
        );
        let mut flap = r.clone();
        flap[5] = up(t0, 1000, "t2", 0);
        assert!(failed(&judge_session_held(0, &flap, t0, at(t0, 1500))));
        let mut gap = r.clone();
        gap.retain(|s| s.at < at(t0, 600) || s.at > at(t0, 1800));
        assert!(failed(&judge_session_held(0, &gap, t0, at(t0, 1900))));
        let mut lost = r;
        lost[4] = unread(t0, 800);
        assert!(failed(&judge_session_held(0, &lost, t0, at(t0, 1500))));
    }

    /// "Since" as recorded on 2026-12-12 (IPv4 3M, run 1), in readings around
    /// +11.664 s. The packet capture shows one TCP connection, with no FIN or
    /// RST until 14:59:24.93, so all of these are one session.
    const RECORDED: [&str; 5] = [
        "14:59:12.270",
        "14:59:12.270",
        "14:59:12.269",
        "14:59:12.270",
        "14:59:12.270",
    ];
    /// The same receiver's previous session, from the same trace.
    const RECORDED_BEFORE: &str = "14:59:04.263";

    /// The recorded readings, 200 ms apart from `from_ms`, each holding
    /// `imported` routes.
    fn recorded(t0: Instant, from_ms: u64, imported: u64) -> Vec<Sample> {
        (from_ms..)
            .step_by(200)
            .zip(RECORDED)
            .map(|(ms, since)| up(t0, ms, since, imported))
            .collect()
    }

    /// The verdict that failed on 2026-12-12.
    #[test]
    fn since_jitter_is_not_a_replaced_session_for_session_held() {
        let t0 = Instant::now();
        let mut r = recorded(t0, 0, 0);
        let judge = |r: &[Sample]| judge_session_held(0, r, t0, at(t0, 800));
        assert_eq!(judge(&r), Verdict::Done(()));
        r[2].since = "14:59:13.270".into();
        assert!(failed(&judge(&r)), "a session a second newer");
    }

    #[test]
    fn since_jitter_is_not_a_replaced_session_for_undisturbed() {
        let t0 = Instant::now();
        let mut r = recorded(t0, 0, N);
        let judge =
            |r: &[Sample]| judge_undisturbed(1, r, N, RECORDED[0], 0, at(t0, 100), at(t0, 800));
        assert_eq!(judge(&r), Verdict::Done(()));
        r[2].since = "14:59:13.270".into();
        assert!(failed(&judge(&r)), "a session a second newer");
    }

    /// Before a receiver is full.
    #[test]
    fn since_jitter_is_not_a_replaced_session_while_filling() {
        let t0 = Instant::now();
        let mut r = recorded(t0, 200, 0);
        r.push(up(t0, 1200, RECORDED[0], N));
        let judge = |r: &[Sample]| judge_wait(&[(0, r.to_vec())], &spec(t0, 5000));
        assert!(matches!(judge(&r), Verdict::Done(_)), "{:?}", judge(&r));
        r[2].since = "14:59:13.270".into();
        assert!(failed(&judge(&r)), "a session a second newer");
    }

    /// After a receiver is full, while another is still filling.
    #[test]
    fn since_jitter_is_not_a_replaced_session_while_holding() {
        let t0 = Instant::now();
        let mut r0 = recorded(t0, 200, N);
        let r1 = every(200, 1000, |ms| {
            up(t0, ms, "t2", if ms < 1000 { 0 } else { N })
        });
        r0.push(up(t0, 1200, RECORDED[0], N));
        let judge =
            |r0: &[Sample]| judge_wait(&[(0, r0.to_vec()), (1, r1.clone())], &spec(t0, 5000));
        assert!(matches!(judge(&r0), Verdict::Done(_)), "{:?}", judge(&r0));
        r0[2].since = "14:59:13.270".into();
        assert!(failed(&judge(&r0)), "a session a second newer");
    }

    /// After a reset, the old session read once more a millisecond off is
    /// not the new one: taking it for the new one would put `established`
    /// too early and then fail the real new session as a drop.
    #[test]
    fn since_jitter_is_not_a_new_session_after_a_reset() {
        let t0 = Instant::now();
        let old = [Baseline {
            since: RECORDED_BEFORE.into(),
            updates: N,
            withdraws: 0,
        }];
        let mut s = spec(t0, 5000);
        s.old = Some(&old);
        let mut r = vec![up(t0, 0, "14:59:04.264", N), down(t0, 200, "Active")];
        r.extend(recorded(t0, 400, N).into_iter().map(|s| Sample {
            updates_received: 2 * N,
            ..s
        }));
        let Verdict::Done(reached) = judge_wait(&[(0, r)], &s) else {
            panic!("the new session resent every route");
        };
        assert_eq!(reached[0].established, Some(at(t0, 400)));
    }

    #[test]
    fn since_jitter_is_not_a_reset_by_a_burst() {
        let t0 = Instant::now();
        let base = |since: &str| Baseline::of(&up(t0, 0, since, N));
        let before = [base(RECORDED[0]), base(RECORDED[0])];
        assert_eq!(
            first_replaced(&before, &[base(RECORDED[2]), base(RECORDED[0])]),
            None
        );
        assert_eq!(
            first_replaced(&before, &[base(RECORDED[2]), base("14:59:13.270")]),
            Some(1)
        );
    }

    /// `HH:MM:SS.mmm`, `ms` after midnight (the next day's, from 24 hours).
    fn clock(ms: u64) -> String {
        let (s, ms) = (ms / 1000 % 86_400, ms % 1000);
        format!("{:02}:{:02}:{:02}.{ms:03}", s / 3600, s / 60 % 60, s % 60)
    }

    /// Every distance up to 20 ms either way, around a plain time, a second,
    /// a minute, an hour and midnight.
    #[test]
    fn since_readings_are_one_session_up_to_the_jitter_bound() {
        assert_eq!(clock(53_952_270), RECORDED[0]);
        for t in [53_952_270, 53_953_000, 53_940_000, 54_000_000, 86_400_000] {
            for start in t - 20..=t + 20 {
                for apart in 0..=20 {
                    let (a, b) = (clock(start), clock(start + apart));
                    assert_eq!(same_since(&a, &b), apart <= 5, "{a} then {b}");
                    assert_eq!(same_since(&b, &a), apart <= 5, "{b} then {a}");
                }
            }
        }
        // Half a day, and a day less a second.
        assert!(!same_since("00:00:00.000", "12:00:00.000"));
        assert!(!same_since("00:00:00.000", "23:59:59.000"));
        assert!(!same_since(RECORDED_BEFORE, RECORDED[0]));
    }

    /// A reading that is not a time of day has no distance: only an equal one
    /// matches.
    #[test]
    fn since_readings_that_are_not_times_must_be_equal() {
        for odd in [
            "",
            "2026-12-12",
            "14:59:12",
            "14:59:12.27",
            "14:59:12.2701",
            "14:59:12,270",
            "14:59:1x.270",
            "14:59:+2.270",
            "24:59:12.270",
            "14:60:12.270",
            "14:59:60.270",
        ] {
            assert!(same_since(odd, odd), "{odd:?}");
            assert!(!same_since(odd, RECORDED[0]), "{odd:?}");
            assert!(!same_since(RECORDED[0], odd), "{odd:?}");
        }
        assert!(!same_since("2026-12-12", "2026-12-13"));
        // Out of range, though a millisecond from a time by arithmetic.
        assert!(!same_since("24:00:00.000", "23:59:59.999"));
        assert!(!same_since("14:60:00.000", "14:59:59.999"));
        assert!(!same_since("14:59:60.000", "14:59:59.999"));
    }

    /// A saved report must say which family its numbers are for: the
    /// settings line, every metrics and raw row, and the family column of
    /// the CSV block, which is part of a row's identity with `tool` and
    /// `routes`.
    #[test]
    fn a_report_and_its_csv_rows_name_the_address_family() {
        for (flag, label, other) in [("ipv4", "ipv4", "ipv6"), ("ipv6", "ipv6", "ipv4")] {
            let args = Args::parse_from(["capacity", "--family", flag]);
            let outcome = RunOutcome {
                dut: Dut::Ironbgpd,
                scale: 1000,
                run: 1,
                metrics: RunMetrics::from([("originate.wall_s".to_string(), 1.0)]),
                detail: RunDetail::default(),
                error: Some("boom".into()),
            };
            let report = render(&[outcome], &args, "power", "context");
            assert!(
                report.contains(&format!("Address family: {label}.")),
                "{report}"
            );
            assert!(report.contains(&format!("- ironbgpd {label} 1000 run 1: boom")));
            assert!(report.contains(&format!("| ironbgpd | {label} | 1000 | originate.wall_s |")));
            assert!(report.contains(&format!("ironbgpd\t{label}\t1000\t1\toriginate.wall_s\t")));
            let csv = report
                .split("## CSV fields")
                .nth(1)
                .and_then(|b| b.split("```").nth(1))
                .expect("CSV block");
            let mut lines = csv.trim().lines();
            let header: Vec<&str> = lines.next().expect("header").split(',').collect();
            let rows: Vec<Vec<&str>> = lines.map(|l| l.split(',').collect()).collect();
            assert_eq!(rows.len(), 1, "{csv}");
            assert_eq!(header.len(), rows[0].len(), "{csv}");
            let col = header
                .iter()
                .position(|h| *h == "family")
                .expect("family column");
            assert_eq!(rows[0][col], label);
            assert!(!report.contains(other), "{report}");
        }
    }

    #[test]
    fn the_ipv6_base_set_is_distinct_and_mixes_three_lengths() {
        let n = 32 * 4096;
        let set: Vec<(IpAddr, u8)> = (0..n).map(|i| base_prefix_of(Afi::Ipv6, i)).collect();
        let count = |l: u8| set.iter().filter(|p| p.1 == l).count();
        assert_eq!(
            (count(128), count(64), count(48)),
            (24 * 4096, 7 * 4096, 4096)
        );
        let distinct: std::collections::BTreeSet<_> = set.iter().collect();
        assert_eq!(distinct.len(), set.len());
        for (a, l) in &set {
            let IpAddr::V6(a) = a else {
                panic!("{a} is not IPv6")
            };
            // No host bits beyond the length.
            let host = u128::MAX.checked_shr(u32::from(*l)).unwrap_or(0);
            assert_eq!(u128::from(*a) & host, 0, "{a}/{l}");
            // Disjoint from the burst (2d00::/16) and change (fd64::/16,
            // fd7f::/16) ranges.
            assert!(matches!(a.segments()[0], 0x2a00..=0x2c00), "{a}/{l}");
        }
    }

    #[test]
    fn bird_route_replies_are_read_by_prefix() {
        let a = IpAddr::from(Ipv4Addr::new(100, 64, 0, 1));
        let present: Vec<String> = [
            "1007-Table master4:",
            " 100.64.0.1/32        unicast [dut 21:42:05.410] * (100) [AS65002i]",
            " \tvia 127.0.0.1 on lo",
            "0000 ",
        ]
        .map(String::from)
        .into();
        assert!(shows_route(&present, a));
        assert!(!shows_route(
            &present,
            IpAddr::from(Ipv4Addr::new(100, 64, 0, 10))
        ));
        assert!(!shows_route(&["8001 Network not found".to_string()], a));
        let proto = |info: &str| {
            vec![
                "2002-Name       Proto      Table      State  Since         Info".to_string(),
                format!("1002-dut        BGP        ---        up     21:46:21.398  {info}"),
                "0000 ".to_string(),
            ]
        };
        assert!(shows_established(&proto("Established")));
        assert!(!shows_established(&proto("Connect")));
        assert_eq!(reply_code("0000 "), Some((0, true)));
        assert_eq!(reply_code("1007-Table master4:"), Some((1007, false)));
        assert_eq!(reply_code(" 100.64.0.1/32 x"), None);
        assert_eq!(reply_code("9001 syntax error"), Some((9001, true)));
    }

    #[test]
    fn quantiles_are_nearest_rank() {
        let mut v: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(quantile(&mut v, 0.5), Some(50.0));
        assert_eq!(quantile(&mut v, 0.99), Some(99.0));
        assert_eq!(quantile(&mut v, 1.0), Some(100.0));
        assert_eq!(quantile(&mut [7.0], 0.99), Some(7.0));
        assert_eq!(quantile(&mut [], 0.5), None);
    }

    // ── Lock histograms ─────────────────────────────────────────────────────

    /// A scrape with `counts` observations per bucket (not cumulative) of
    /// `kind`'s hold histogram, bounds as the #379 build has them.
    fn hold_scrape(kind: &str, counts: &[u32]) -> String {
        let les = [
            "0.0001", "0.0005", "0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5",
            "1", "2.5", "5", "10", "30", "+Inf",
        ];
        let mut s = String::from("HTTP/1.1 200 OK\r\n\r\n# TYPE x histogram\n");
        let mut cum = 0;
        for (i, le) in les.iter().enumerate() {
            cum += counts.get(i).copied().unwrap_or(0);
            let _ = writeln!(s, "{LOCK_HOLD}_bucket{{kind=\"{kind}\",le=\"{le}\"}} {cum}");
        }
        let _ = writeln!(s, "{LOCK_HOLD}_sum{{kind=\"{kind}\"}} 1.5");
        let _ = writeln!(s, "{LOCK_HOLD}_count{{kind=\"{kind}\"}} {cum}");
        s
    }

    #[test]
    fn prometheus_lines_parse_with_labels_and_infinity() {
        let s = parse_prom(
            "HTTP/1.1 200 OK\n# HELP x\nx_bucket{kind=\"a\\\"b\",le=\"+Inf\"} 3\nup 1\n",
        );
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, "x_bucket");
        assert_eq!(s[0].labels["kind"], "a\"b");
        assert_eq!(parse_prom_f64(&s[0].labels["le"]), Some(f64::INFINITY));
        assert_eq!(prom_value(&s, "up", &[]), Some(1.0));
        assert_eq!(prom_value(&s, "x_bucket", &[("kind", "a\"b")]), Some(3.0));
        assert_eq!(prom_value(&s, "x_bucket", &[("kind", "a")]), None);
    }

    #[test]
    fn lock_bounds_are_the_buckets_holding_the_rank() {
        // 98 holds ≤ 0.1 ms, one ≤ 5 ms, one ≤ 2.5 s.
        let h = &histograms(
            &parse_prom(&hold_scrape(
                "event_batch",
                &[98, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1],
            )),
            LOCK_HOLD,
        )["event_batch"];
        assert_count(h, 100.0);
        assert_eq!(h.bound(0.5), Some(0.0001));
        assert_eq!(h.bound(0.98), Some(0.0001));
        assert_eq!(h.bound(0.99), Some(0.005));
        assert_eq!(h.bound(1.0), Some(2.5));
        assert_eq!(Hist::default().bound(0.5), None);
    }

    #[test]
    fn a_lock_window_excludes_what_came_before_it() {
        // Before: 5 short holds. After: those plus 10 of up to 0.25 s.
        let before = hold_scrape("event_batch", &[5]);
        let after = hold_scrape("event_batch", &[5, 0, 0, 0, 0, 0, 0, 0, 10])
            + &hold_scrape("outbound_pump", &[0, 0, 3]);
        let d = lock_diff(&before, &after);
        let g = &d[&("hold".to_string(), "event_batch".to_string())];
        assert_count(g, 10.0);
        assert_eq!(g.bound(0.5), Some(0.25));
        assert_eq!(g.bound(1.0), Some(0.25));
        // A kind first seen in the window counts whole.
        let p = &d[&("hold".to_string(), "outbound_pump".to_string())];
        assert_eq!(p.bound(1.0), Some(0.001));
        // Unchanged kinds are left out; merged kinds keep every observation.
        let unchanged = lock_diff(&before, &before);
        assert!(unchanged.is_empty());
        let all = lock_merged(&d, "hold", |_| true);
        assert_count(&all, 13.0);
        assert_eq!(all.bound(0.2), Some(0.001));
        assert_eq!(all.bound(1.0), Some(0.25));
    }

    #[test]
    fn histograms_with_different_bounds_add_up() {
        let a = Hist {
            buckets: vec![(0.001, 2.0), (f64::INFINITY, 2.0)],
            sum: 0.0,
            count: 2.0,
        };
        let b = Hist {
            buckets: vec![(0.0005, 1.0), (0.01, 3.0), (f64::INFINITY, 3.0)],
            sum: 0.0,
            count: 3.0,
        };
        let c = hist_add(&a, &b);
        assert_count(&c, 5.0);
        assert_eq!(c.bound(0.6), Some(0.001));
        assert_eq!(c.bound(1.0), Some(0.01));
    }

    /// A histogram's count is a whole number of observations, carried as
    /// the `f64` Prometheus exposes; it must match `want` exactly, within
    /// rounding.
    fn assert_count(h: &Hist, want: f64) {
        assert!((h.count - want).abs() < 1e-9, "count {} != {want}", h.count);
    }

    // ── A daemon that stops answering its API ────────────────────────────

    /// The bound the tests give each call: well above a loopback answer,
    /// well below the outer limit that proves the call ended.
    const LIMIT: Duration = Duration::from_millis(300);
    const OUTER: Duration = Duration::from_secs(5);

    /// A gRPC endpoint that accepts connections and holds them open without
    /// ever writing a byte: the daemon is up, but no call is ever answered.
    async fn silent_daemon() -> ChangeApi {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let ch = Channel::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect_lazy();
        ChangeApi::Gobgp(GoBgpServiceClient::new(ch))
    }

    /// Negative control: unbounded, the call to the silent daemon is still
    /// waiting long after the bound the tests below rely on. Without this,
    /// a fast refusal could pass them for the wrong reason.
    #[tokio::test]
    async fn an_unbounded_call_to_a_silent_daemon_never_ends() {
        let mut api = silent_daemon().await;
        let waited = tokio::time::timeout(
            4 * LIMIT,
            api.block_unbounded(IpAddr::from(Ipv4Addr::LOCALHOST)),
        )
        .await;
        assert!(waited.is_err(), "the silent daemon answered: {waited:?}");
    }

    #[tokio::test]
    async fn a_block_the_daemon_never_answers_fails_within_its_bound() {
        let mut api = silent_daemon().await;
        let t = Instant::now();
        let r = tokio::time::timeout(OUTER, api.block(IpAddr::from(Ipv4Addr::LOCALHOST), LIMIT))
            .await
            .expect("the bounded call ended");
        assert!(r.is_err(), "a block nobody answered succeeded");
        assert!(t.elapsed() < 4 * LIMIT, "took {:?}", t.elapsed());
    }

    #[tokio::test]
    async fn an_unblock_the_daemon_never_answers_fails_within_its_bound() {
        let mut api = silent_daemon().await;
        let r = tokio::time::timeout(OUTER, api.unblock(IpAddr::from(Ipv4Addr::LOCALHOST), LIMIT))
            .await
            .expect("the bounded call ended");
        assert!(r.is_err(), "an unblock nobody answered succeeded");
    }

    /// The teardown task as the change phase spawns it, against a daemon
    /// that never answers: the wait for it fails within the bound and the
    /// task is aborted, so the run's cleanup still runs.
    #[tokio::test]
    async fn a_teardown_task_the_daemon_stalls_is_aborted_within_its_bound() {
        let mut api = silent_daemon().await;
        // Unbounded inside, so only the join's bound can end the wait.
        let task =
            tokio::spawn(
                async move { api.block_unbounded(IpAddr::from(Ipv4Addr::LOCALHOST)).await },
            );
        let abort = task.abort_handle();
        let t = Instant::now();
        let r = tokio::time::timeout(OUTER, join_within(LIMIT, "teardown blocks", task))
            .await
            .expect("the bounded join ended");
        assert!(r.is_err(), "a stalled teardown task joined Ok");
        assert!(t.elapsed() < 4 * LIMIT, "took {:?}", t.elapsed());
        tokio::time::timeout(OUTER, async {
            while !abort.is_finished() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the stalled task was aborted");
    }

    /// Negative control for the join: a task that finishes in time is
    /// joined with its own result.
    #[tokio::test]
    async fn a_teardown_task_that_finishes_is_joined_with_its_result() {
        let task = tokio::spawn(async { Ok::<_, String>(7) });
        assert_eq!(join_within(LIMIT, "teardown blocks", task).await, Ok(7));
        let task = tokio::spawn(async { Err::<u32, _>("refused".to_owned()) });
        assert_eq!(
            join_within(LIMIT, "teardown blocks", task).await,
            Err("refused".to_owned())
        );
    }
}
